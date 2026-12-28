//! Agentic Memory Service.
//!
//! Implements an agentic memory system based on A-MEM principles:
//! - LLM-powered content analysis for automatic metadata extraction
//! - Memory evolution with LLM-driven linking decisions
//! - Neighbour metadata updates during evolution
//! - Link traversal for holographic context retrieval
//!
//! Content storage depends on source:
//! - Agent memories: content stored in fold/{char1}/{char2}/{hash}.md
//! - File/Git memories: content (LLM summaries) stored in SQLite

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::db::{self, DbPool};
use crate::error::{Error, Result};
use crate::models::{
    CodeSummary, Memory, MemoryCreate, MemorySearchResult, MemorySource, MemoryType, MemoryUpdate,
    SKIP_MARKER_CONTENT, SKIP_MARKER_REASONS,
};

use super::decay::{
    blend_scores, calculate_strength, DEFAULT_HALF_LIFE_DAYS, DEFAULT_STRENGTH_FLOOR,
    DEFAULT_STRENGTH_WEIGHT,
};
use super::fold_storage::FoldStorageService;
use super::index_guard::{
    GuardRequest, IndexGuard, IndexPath, ProviderNeeds, RefusalReason, ScopeEstimate, WorkOrigin,
};
use super::indexer::{
    bounded_embedding_text, configured_chunker_config, format_rebuild_requested,
    is_cut_into_sections, EMBED_INPUT_BYTE_BUDGET, EMBED_JOINED_BYTE_BUDGET, SECTION_HASH_KEY,
};
use super::EmbeddingService;
use super::IndexerService;
use super::LlmService;
use fold_chunker::{ChunkerService, CodeChunk};
use fold_qdrant::{QdrantService, SearchFilter};

/// Gentle recency decay for git/commit search. Commits are time-ordered, so a
/// small recency bias is desirable, but the default 30-day half-life buries
/// older commits across a repo's multi-month history. A long half-life and a
/// small weight make recency a near-tie breaker rather than a dominant factor.
/// SQL tests matching a skip marker of each reason, for a metadata column
/// referenced as `column` (qualify it, e.g. `"m.metadata"`, when the query
/// joins). Built from [`SKIP_MARKER_REASONS`] so every caller sees the same
/// list; the reasons are compile-time literals, never user input.
fn skip_marker_reason_tests(column: &str) -> Vec<String> {
    SKIP_MARKER_REASONS
        .iter()
        .map(|reason| format!("COALESCE(json_extract({column}, '$.{reason}'), 0) = 1"))
        .collect()
}

const COMMIT_HALF_LIFE_DAYS: f64 = 180.0;
const COMMIT_STRENGTH_WEIGHT: f64 = 0.08;

/// Reusable LLM outputs extracted from an existing indexed file in any project.
#[derive(Debug, Clone)]
pub struct ReusedFileSummary {
    pub file_summary: CodeSummary,
    pub chunk_summaries: Vec<(String, String)>,
}

/// A file's index row as seen by the over-cap check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverCapState {
    /// The row's `content_hash`: the file's SHA-256 for real rows, a
    /// synthetic hash for a `file_too_large` marker, none for an
    /// `index_failed` marker or a row written before hashes were stamped.
    pub content_hash: Option<String>,
    /// The row is a skip marker, not indexed content.
    pub is_marker: bool,
    /// The `over_cap_checked.hash` an earlier pass stamped on a kept row.
    pub checked_hash: Option<String>,
}

/// True when `row.content` still matches the `content_hash` recorded when the
/// indexer wrote it. Rejects rows whose summary text was edited after indexing.
fn summary_content_matches_hash(row: &Memory) -> bool {
    let (Some(content), Some(expected_hash)) = (row.content.as_deref(), row.content_hash.as_deref())
    else {
        return false;
    };
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize()) == expected_hash
}

/// Per-project result of the read-only missing-vector scan (issue #42):
/// what a heal job would touch, reported before anything is spent.
#[derive(Debug, Clone, Serialize)]
pub struct MissingEmbeddingsScan {
    pub project_id: String,
    pub slug: String,
    /// Memory rows (skip markers excluded) with no vector in Qdrant.
    pub missing_rows: u64,
    /// Distinct file paths among the missing file-source rows.
    pub files_affected: u64,
    /// All non-marker rows in the project, for scale.
    pub total_rows: u64,
}

/// Outcome of healing one project's missing vectors in place.
#[derive(Debug, Default, Clone, Serialize)]
pub struct HealProjectReport {
    pub rows_missing: u64,
    /// Vectors rebuilt from stored content (plus the re-read source span
    /// for chunks) with no LLM call.
    pub reembedded: u64,
    /// Rows left to the regular index pass because their file changed
    /// since it was indexed or cannot be read: an in-place vector would
    /// describe stale content.
    pub deferred: u64,
    /// Distinct files behind `deferred`.
    pub files_deferred: u64,
    /// Rows whose in-place rebuild failed for a non-provider reason.
    pub failed: u64,
    /// Set when the index guard refused the heal (issue #54): the provider
    /// was not answering, or the heal would have re-embedded more rows
    /// than fold may start on its own. Nothing was embedded; `reembedded`
    /// is zero and the job completes rather than failing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard_refusal: Option<RefusalReason>,
    /// Set when the heal stopped between rows because its job was
    /// cancelled or its project paused. The counts cover the rows handled
    /// before the stop; the job worker decides what the job becomes.
    #[serde(skip)]
    pub interrupted: bool,
}

/// Snapshot of a source file for in-place heals: its current content hash
/// (the same digest the indexer stamps as `content_hash`), its text, and,
/// once a chunk row needs them, its chunks as the indexer cut them.
struct SourceFile {
    hash: String,
    text: String,
    chunks: Option<Vec<CodeChunk>>,
    /// How `chunks` were cut: into sections, or the older way.
    in_sections: bool,
}

/// The index format a row was stored with.
fn row_index_version(metadata: &HashMap<String, Value>) -> Option<u32> {
    let version = metadata.get("index_version").and_then(Value::as_u64)?;
    u32::try_from(version).ok()
}

impl SourceFile {
    async fn load(root: &Path, rel_path: &str) -> Option<Self> {
        let bytes = tokio::fs::read(root.join(rel_path)).await.ok()?;
        let text = String::from_utf8(bytes).ok()?;
        let hash = {
            let mut hasher = Sha256::new();
            hasher.update(text.as_bytes());
            hex::encode(hasher.finalize())
        };
        Some(Self {
            hash,
            text,
            chunks: None,
            in_sections: false,
        })
    }

    /// Cut the file with the indexer's own chunker, settings and language
    /// detection, once per file. Chunking is CPU-bound and proportional to
    /// file size, so it runs on the blocking pool, as in the indexer.
    ///
    /// The cut is the one of the format the row was indexed in: a file keeps
    /// its chunks when the format changes, so a file indexed long ago is
    /// still cut the way it was then. All rows of a file share one format.
    ///
    /// Only for a row indexed from this very content (`row_hash` is the
    /// file hash the row stored): a row of a changed file is deferred
    /// whatever the chunks say, so cutting for it is wasted work. The raw
    /// text is not needed once the chunks exist and is dropped, so a big
    /// file is not held twice.
    async fn ensure_chunks(
        &mut self,
        rel_path: &str,
        row_hash: Option<&str>,
        row_version: Option<u32>,
    ) {
        if self.chunks.is_some() || row_hash != Some(self.hash.as_str()) {
            return;
        }
        let text = std::mem::take(&mut self.text);
        let language = IndexerService::detect_language(rel_path);
        let in_sections = is_cut_into_sections(row_version);
        self.in_sections = in_sections;
        let result = tokio::task::spawn_blocking(move || {
            let chunker = ChunkerService::with_config(configured_chunker_config());
            if in_sections {
                chunker.sections(&text, &language)
            } else {
                chunker.chunk(&text, &language)
            }
        })
        .await;
        // A panicked chunker leaves no chunks: every chunk row of the
        // file is then deferred to the index pass.
        self.chunks = Some(result.unwrap_or_default());
    }
}

/// The exact text sent for a memory's embedding, on every path (add,
/// update, index, heal):
///
/// 1. the text, bounded by `bounded_embedding_text(text, "",
///    EMBED_INPUT_BYTE_BUDGET)`: unchanged when within 12,288 bytes (as
///    chunk inputs already are), else its first 12,288 bytes on a UTF-8
///    boundary;
/// 2. joined by "\n" with the context, the keywords (space-joined), the
///    tags (space-joined) and the title, each when present;
/// 3. cut to its first `EMBED_JOINED_BYTE_BUDGET` (16,384) bytes on a
///    UTF-8 boundary when longer.
pub(crate) fn embedding_input(memory: &Memory, content: &str) -> String {
    let mut parts = vec![bounded_embedding_text(content, "", EMBED_INPUT_BYTE_BUDGET).0];

    if let Some(ctx) = &memory.context {
        parts.push(ctx.clone());
    }

    let keywords = memory.keywords_vec();
    if !keywords.is_empty() {
        parts.push(keywords.join(" "));
    }

    let tags = memory.tags_vec();
    if !tags.is_empty() {
        parts.push(tags.join(" "));
    }

    if let Some(title) = &memory.title {
        parts.push(title.clone());
    }

    let mut joined = parts.join("\n");
    joined.truncate(floor_char_boundary(&joined, EMBED_JOINED_BYTE_BUDGET));
    joined
}

/// Rebuild the text a file-source row was embedded from, exactly as a
/// fresh index of the same file builds it, before `build_embedding_text`:
///
/// - a chunk row: re-cut the file as it was cut when the row was indexed, take
///   the chunk at the row's `chunk_index`, and bound it with the row's summary
///   through `bounded_embedding_text` (the summary is empty when the row
///   stored the chunk itself, as the indexer does when there was none);
/// - a file summary or raw-content row: its stored content, through the
///   same bound (the indexer bounds raw rows the same way).
///
/// Returns None, and the row is deferred to the regular index pass, when a
/// chunk row cannot be matched exactly: the file changed since it was
/// indexed (hash mismatch), is missing or unreadable, or the re-cut chunk
/// at that index does not have the row's line range or chunk count.
fn rebuild_file_embed_source(memory: &Memory, file: Option<&SourceFile>) -> Option<String> {
    let content = memory.content.as_deref().filter(|c| !c.trim().is_empty())?;
    let metadata = memory.metadata_map();
    let Some(chunk_index) = metadata.get("chunk_index") else {
        return Some(bounded_embedding_text(content, "", EMBED_INPUT_BYTE_BUDGET).0);
    };
    let chunk_index = usize::try_from(chunk_index.as_u64()?).ok()?;
    let file = file?;
    let stored_hash = metadata.get("content_hash").and_then(|v| v.as_str());
    if stored_hash != Some(file.hash.as_str()) {
        return None;
    }
    if file.in_sections != is_cut_into_sections(row_index_version(&metadata)) {
        return None;
    }
    let chunks = file.chunks.as_deref()?;
    let chunk = chunks.get(chunk_index)?;
    let file_path = memory.file_path.as_deref()?;
    let same_range = memory.line_start == i32::try_from(chunk.start_line).ok()
        && memory.line_end == i32::try_from(chunk.end_line).ok();
    let expected_context = format!(
        "Chunk {} of {}: {}",
        chunk_index + 1,
        chunks.len(),
        file_path
    );
    if !same_range || memory.context.as_deref() != Some(expected_context.as_str()) {
        return None;
    }
    let summary = if content == chunk.content {
        ""
    } else {
        content
    };
    Some(bounded_embedding_text(&chunk.content, summary, EMBED_INPUT_BYTE_BUDGET).0)
}

/// Qdrant payload for a memory's vector, matching what `add` writes.
fn vector_payload(memory: &Memory) -> HashMap<String, Value> {
    let mut payload: HashMap<String, Value> = HashMap::new();
    payload.insert("memory_id".to_string(), json!(memory.id));
    payload.insert("project_id".to_string(), json!(memory.project_id));
    payload.insert("type".to_string(), json!(memory.memory_type));
    if let Some(ref t) = memory.title {
        payload.insert("title".to_string(), json!(t));
    }
    if let Some(ref a) = memory.author {
        payload.insert("author".to_string(), json!(a));
    }
    if let Some(ref fp) = memory.file_path {
        payload.insert("file_path".to_string(), json!(fp));
    }
    payload.insert(
        "created_at".to_string(),
        json!(memory.created_at.to_rfc3339()),
    );
    payload
}

/// Derive a deterministic memory ID from both the owning project and slug.
fn project_scoped_slug_id(project_id: &str, slug: &str) -> String {
    fold_storage::slug_to_id(&format!("fold-memory-slug:v1:{project_id}\0{slug}"))
}

/// Resolve the ID for a slug while retaining existing same-project legacy IDs.
async fn resolve_slug_memory_id(db: &DbPool, project_id: &str, slug: &str) -> Result<String> {
    let legacy_id = fold_storage::slug_to_id(slug);
    let legacy_owner = sqlx::query_scalar::<_, String>(
        r#"
        SELECT project_id
        FROM memories
        WHERE id = ?
        "#,
    )
    .bind(&legacy_id)
    .fetch_optional(db)
    .await?;

    if legacy_owner.as_deref() == Some(project_id) {
        Ok(legacy_id)
    } else {
        Ok(project_scoped_slug_id(project_id, slug))
    }
}

/// Safe floor char boundary (stable alternative to str::floor_char_boundary)
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        s.len()
    } else {
        let mut i = index;
        while i > 0 && !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
}

/// Result of LLM content analysis.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ContentAnalysis {
    pub keywords: Vec<String>,
    pub context: String,
    pub tags: Vec<String>,
}

/// LLM decision about memory evolution.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct EvolutionDecision {
    should_evolve: bool,
    #[serde(default)]
    actions: Vec<String>,
    #[serde(default)]
    suggested_connections: Vec<String>,
    #[serde(default)]
    tags_to_update: Vec<String>,
    #[serde(default)]
    new_context_neighbourhood: Vec<String>,
    #[serde(default)]
    new_tags_neighbourhood: Vec<Vec<String>>,
}

/// Search result with optional neighbour flag.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgenticSearchResult {
    pub memory: Memory,
    pub content: String,
    pub score: f32,
    pub is_neighbour: bool,
}

/// Candidate filters applied before semantic top-K selection.
#[derive(Debug, Clone, Default)]
pub struct MemorySearchFilters {
    pub source: Option<MemorySource>,
    pub created_after: Option<String>,
    pub created_before: Option<String>,
    pub updated_after: Option<String>,
    pub updated_before: Option<String>,
}

impl MemorySearchFilters {
    fn has_date_range(&self) -> bool {
        self.created_after.is_some()
            || self.created_before.is_some()
            || self.updated_after.is_some()
            || self.updated_before.is_some()
    }
}

/// Context response with holographic memory reconstruction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextResponse {
    pub memory: Memory,
    pub content: String,
    pub related: Vec<MemoryWithContent>,
    pub depth: usize,
}

/// Memory with content for context responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryWithContent {
    pub memory: Memory,
    pub content: String,
}

/// Service for managing memories with agentic evolution.
#[derive(Clone)]
pub struct MemoryService {
    db: DbPool,
    qdrant: Arc<QdrantService>,
    embeddings: Arc<EmbeddingService>,
    llm: Arc<LlmService>,
    fold_storage: Arc<FoldStorageService>,
}

impl MemoryService {
    /// Create a new memory service.
    pub fn new(
        db: DbPool,
        qdrant: Arc<QdrantService>,
        embeddings: Arc<EmbeddingService>,
        llm: Arc<LlmService>,
        fold_storage: Arc<FoldStorageService>,
    ) -> Self {
        Self {
            db,
            qdrant,
            embeddings,
            llm,
            fold_storage,
        }
    }

    // =========================================================================
    // Content Analysis (LLM-powered)
    // =========================================================================

    /// Analyse content using LLM to extract semantic metadata.
    ///
    /// Extracts:
    /// - Keywords: Key terms and concepts (nouns, verbs, important terminology)
    /// - Context: One sentence summarising the domain, purpose, and key points
    /// - Tags: Broad categories for classification
    pub async fn analyse_content(
        &self,
        project_id: &str,
        content: &str,
    ) -> Result<ContentAnalysis> {
        self.analyse_content_with_indexing_job(project_id, None, content)
            .await
    }

    async fn analyse_content_with_indexing_job(
        &self,
        project_id: &str,
        job_id: Option<&str>,
        content: &str,
    ) -> Result<ContentAnalysis> {
        if !self.llm.is_available_for_project(project_id).await {
            debug!("LLM not available, returning empty analysis");
            return Ok(ContentAnalysis::default());
        }

        let trimmed = content.trim();
        if trimmed.is_empty() || trimmed == SKIP_MARKER_CONTENT {
            debug!("Skipping LLM analysis for empty/placeholder content");
            return Ok(ContentAnalysis::default());
        }

        let prompt = format!(
            r#"Analyse this content and extract semantic metadata for a knowledge base.

1. **Keywords**: Key terms and concepts - function names, class names, technical terms, domain vocabulary (max 15)
2. **Context**: A detailed 3-5 sentence summary covering:
   - What this content does and its primary purpose
   - Its role in the broader system or domain
   - Key responsibilities, patterns, or architectural approach
   - Important relationships to other components
   - Any notable design decisions or constraints
3. **Tags**: Broad categories for classification (max 6)

Content:
{}

Return JSON:
{{
    "keywords": ["term1", "term2", ...],
    "context": "Detailed multi-sentence context paragraph...",
    "tags": ["category1", "category2", ...]
}}"#,
            &content[..floor_char_boundary(content, content.len().min(4000))]
        );

        let completion = match job_id {
            Some(job_id) => {
                self.llm
                    .complete_for_indexing_job(project_id, job_id, &prompt, 800)
                    .await
            }
            None => {
                self.llm
                    .complete_for_project(project_id, &prompt, 800)
                    .await
            }
        };

        match completion {
            Ok(response) => {
                // Try to extract JSON from response
                if let Some(json) = self.extract_json(&response) {
                    let keywords = json["keywords"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();

                    let context = json["context"].as_str().unwrap_or("").to_string();

                    let tags = json["tags"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();

                    Ok(ContentAnalysis {
                        keywords,
                        context,
                        tags,
                    })
                } else {
                    warn!("Failed to parse content analysis response as JSON");
                    Ok(ContentAnalysis::default())
                }
            }
            Err(e) => {
                warn!(error = %e, "Failed to analyse content");
                Ok(ContentAnalysis::default())
            }
        }
    }

    /// Generate a short title for content using LLM.
    ///
    /// Returns a concise, descriptive title (max 60 chars) suitable for
    /// use in slugs and file names.
    pub async fn generate_title(&self, project_id: &str, content: &str) -> Result<String> {
        self.generate_title_with_indexing_job(project_id, None, content)
            .await
    }

    async fn generate_title_with_indexing_job(
        &self,
        project_id: &str,
        job_id: Option<&str>,
        content: &str,
    ) -> Result<String> {
        if !self.llm.is_available_for_project(project_id).await {
            debug!("LLM not available for title generation");
            return Err(Error::Internal("LLM not available".to_string()));
        }

        let truncated = &content[..floor_char_boundary(content, content.len().min(2000))];
        let prompt = format!(
            r#"Generate a short, descriptive title for this content.

Requirements:
- Maximum 60 characters
- Use sentence case (capitalise first word only, except proper nouns)
- Be specific and descriptive
- No quotes or special punctuation
- Should work as a file name

Content:
{}

Return only the title, nothing else."#,
            truncated
        );

        let completion = match job_id {
            Some(job_id) => {
                self.llm
                    .complete_for_indexing_job(project_id, job_id, &prompt, 80)
                    .await
            }
            None => self.llm.complete_for_project(project_id, &prompt, 80).await,
        };

        match completion {
            Ok(response) => {
                let title = response.trim().trim_matches('"').trim();
                // Ensure it's not too long
                let title = if title.len() > 60 {
                    title
                        .chars()
                        .take(60)
                        .collect::<String>()
                        .trim_end()
                        .to_string()
                } else {
                    title.to_string()
                };
                Ok(title)
            }
            Err(e) => {
                warn!(error = %e, "Failed to generate title");
                Err(Error::Internal(format!("Title generation failed: {}", e)))
            }
        }
    }

    /// Extract JSON from LLM response text.
    fn extract_json(&self, text: &str) -> Option<Value> {
        // Try to find JSON in code blocks
        if let Some(start) = text.find("```json") {
            let start = start + 7;
            if let Some(end) = text[start..].find("```") {
                if let Ok(json) = serde_json::from_str(&text[start..start + end]) {
                    return Some(json);
                }
            }
        }

        // Try to find JSON in generic code blocks
        if let Some(start) = text.find("```") {
            let start = start + 3;
            let start = text[start..]
                .find('\n')
                .map(|i| start + i + 1)
                .unwrap_or(start);
            if let Some(end) = text[start..].find("```") {
                if let Ok(json) = serde_json::from_str(&text[start..start + end]) {
                    return Some(json);
                }
            }
        }

        // Try to find raw JSON object
        if let Some(start) = text.find('{') {
            let mut depth = 0;
            let mut end = start;
            for (i, c) in text[start..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = start + i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if end > start {
                if let Ok(json) = serde_json::from_str(&text[start..end]) {
                    return Some(json);
                }
            }
        }

        None
    }

    // =========================================================================
    // Memory Evolution (LLM-driven)
    // =========================================================================

    /// Get LLM decision on memory evolution.
    async fn get_evolution_decision(
        &self,
        memory: &Memory,
        content: &str,
        neighbours_text: &str,
        neighbour_count: usize,
    ) -> Result<EvolutionDecision> {
        if neighbour_count == 0 || !self.llm.is_available_for_project(&memory.project_id).await {
            return Ok(EvolutionDecision::default());
        }

        let prompt = format!(
            r#"You are a memory evolution agent. Analyse the new memory and its neighbours to decide on evolution.

New memory:
- Title: {}
- Content: {}
- Context: {}
- Keywords: {:?}
- Tags: {:?}

Nearest neighbour memories:
{}

Number of neighbours: {}

Decide:
1. Should this memory be evolved (linked/organised)?
2. Actions to take:
   - "strengthen": Link to similar memories, update tags
   - "update_neighbor": Update context/tags of related memories

Return JSON:
{{
    "should_evolve": true/false,
    "actions": ["strengthen", "update_neighbor"],
    "suggested_connections": ["memory_id_1", "memory_id_2"],
    "tags_to_update": ["tag1", "tag2"],
    "new_context_neighbourhood": ["new context for neighbour 1", ...],
    "new_tags_neighbourhood": [["tag1", "tag2"], ...]
}}"#,
            memory.title.as_deref().unwrap_or(""),
            &content[..floor_char_boundary(content, content.len().min(1000))],
            memory.context.as_deref().unwrap_or(""),
            memory.keywords_vec(),
            memory.tags_vec(),
            neighbours_text,
            neighbour_count,
        );

        match self
            .llm
            .complete_for_project(&memory.project_id, &prompt, 800)
            .await
        {
            Ok(response) => {
                if let Some(json) = self.extract_json(&response) {
                    let decision: EvolutionDecision =
                        serde_json::from_value(json).unwrap_or_default();
                    Ok(decision)
                } else {
                    warn!("Failed to parse evolution decision response as JSON");
                    Ok(EvolutionDecision::default())
                }
            }
            Err(e) => {
                warn!(error = %e, "Failed to get evolution decision");
                Ok(EvolutionDecision::default())
            }
        }
    }

    /// Process memory evolution - decide if/how to link and update neighbours.
    async fn process_memory_evolution(
        &self,
        memory_id: &str,
        project_id: &str,
        project_slug: &str,
        project_root: &Path,
        embedding: &[f32],
        content: &str,
    ) -> Result<()> {
        // Find nearest neighbours
        let neighbours = self
            .qdrant
            .search(project_slug, embedding.to_vec(), 5, None)
            .await?;

        if neighbours.is_empty() {
            return Ok(()); // First memory, no evolution needed
        }

        // Build neighbour context for LLM
        let mut neighbour_text = String::new();
        let mut neighbour_ids = Vec::new();

        for result in &neighbours {
            if result.id == memory_id {
                continue; // Skip self
            }

            if let Ok(Some(mut neighbour)) = self.get_without_tracking(project_id, &result.id).await
            {
                neighbour_ids.push(result.id.clone());

                // Resolve content (fold/ for local projects, SQLite for remote)
                if let Ok(proj) = crate::db::get_project(&self.db, project_id).await {
                    self.resolve_memory_content(&mut neighbour, &proj, project_root)
                        .await;
                }
                let nc = neighbour.content.as_deref().unwrap_or("");
                let neighbour_content =
                    nc[..floor_char_boundary(nc, nc.len().min(200))].to_string();

                neighbour_text.push_str(&format!(
                    "memory_id:{}\tcontent:{}\tcontext:{}\tkeywords:{:?}\ttags:{:?}\n",
                    result.id,
                    neighbour_content,
                    neighbour.context.as_deref().unwrap_or(""),
                    neighbour.keywords_vec(),
                    neighbour.tags_vec(),
                ));
            }
        }

        if neighbour_ids.is_empty() {
            return Ok(());
        }

        // Get the memory for evolution
        let memory = match self.get_without_tracking(project_id, memory_id).await? {
            Some(m) => m,
            None => return Ok(()),
        };

        // Ask LLM for evolution decision
        let decision = self
            .get_evolution_decision(&memory, content, &neighbour_text, neighbour_ids.len())
            .await?;

        if !decision.should_evolve {
            return Ok(());
        }

        // Collect all links created for updating fold files
        let mut created_links: Vec<String> = Vec::new();

        // Apply evolution actions
        for action in &decision.actions {
            match action.as_str() {
                "strengthen" => {
                    // Create links to suggested connections
                    for target_id in &decision.suggested_connections {
                        // Create bidirectional link
                        let _ = sqlx::query(
                            r#"
                            INSERT OR IGNORE INTO memory_links (
                                id, project_id, source_id, target_id, link_type,
                                created_by, confidence, context, created_at
                            ) VALUES (?, ?, ?, ?, 'related', 'evolution', 0.8, 'Auto-linked by memory evolution', datetime('now'))
                            "#,
                        )
                        .bind(crate::models::new_id())
                        .bind(project_id)
                        .bind(memory_id)
                        .bind(target_id)
                        .execute(&self.db)
                        .await;

                        created_links.push(target_id.clone());

                        debug!(
                            source = %memory_id,
                            target = %target_id,
                            "Linked memories via evolution"
                        );
                    }

                    // Update memory tags if provided
                    if !decision.tags_to_update.is_empty() {
                        let tags_json =
                            serde_json::to_string(&decision.tags_to_update).unwrap_or_default();
                        let _ = sqlx::query(
                            r#"UPDATE memories SET tags = ?, updated_at = datetime('now') WHERE id = ?"#,
                        )
                        .bind(&tags_json)
                        .bind(memory_id)
                        .execute(&self.db)
                        .await;
                    }
                }
                "update_neighbor" => {
                    // Update neighbour memories' metadata
                    for (i, neighbour_id) in neighbour_ids.iter().enumerate() {
                        let mut updated = false;

                        // Update context if provided
                        if i < decision.new_context_neighbourhood.len() {
                            let new_ctx = &decision.new_context_neighbourhood[i];
                            if !new_ctx.is_empty() {
                                let _ = sqlx::query(
                                    r#"UPDATE memories SET context = ?, updated_at = datetime('now') WHERE id = ?"#,
                                )
                                .bind(new_ctx)
                                .bind(neighbour_id)
                                .execute(&self.db)
                                .await;
                                updated = true;
                            }
                        }

                        // Update tags if provided
                        if i < decision.new_tags_neighbourhood.len() {
                            let new_tags = &decision.new_tags_neighbourhood[i];
                            if !new_tags.is_empty() {
                                let tags_json = serde_json::to_string(new_tags).unwrap_or_default();
                                let _ = sqlx::query(
                                    r#"UPDATE memories SET tags = ?, updated_at = datetime('now') WHERE id = ?"#,
                                )
                                .bind(&tags_json)
                                .bind(neighbour_id)
                                .execute(&self.db)
                                .await;
                                updated = true;
                            }
                        }

                        if updated {
                            debug!(neighbour_id = %neighbour_id, "Updated neighbour metadata via evolution");
                        }
                    }
                }
                _ => {}
            }
        }

        // Update fold file with wiki-style links if any were created (local projects only)
        if !created_links.is_empty() {
            if let Ok(proj) = crate::db::get_project(&self.db, project_id).await {
                if proj.is_local() {
                    if let Err(e) = self
                        .fold_storage
                        .update_memory_links(project_root, memory_id, &created_links)
                        .await
                    {
                        warn!(error = %e, memory_id = %memory_id, "Failed to update fold file with links");
                    }
                }
            }
        }

        Ok(())
    }

    // =========================================================================
    // Content Resolution
    // =========================================================================

    /// Resolve content for a memory, reading from fold/ only for local projects.
    ///
    /// Skips if content is already populated. For remote (github/gitlab) projects,
    /// agent memory content lives in SQLite — no fold/ directory exists.
    async fn resolve_memory_content(
        &self,
        memory: &mut Memory,
        project: &db::Project,
        project_root: &Path,
    ) {
        // Content already populated — nothing to do
        if memory.content.is_some() && !memory.content.as_ref().unwrap().is_empty() {
            return;
        }

        // Only read fold/ for local projects
        if !project.is_local() {
            return;
        }

        match self
            .fold_storage
            .read_memory(project_root, &memory.id)
            .await
        {
            Ok((_, content)) => {
                memory.content = Some(content);
            }
            Err(e) => {
                debug!(
                    memory_id = %memory.id,
                    project_root = %project_root.display(),
                    error = %e,
                    "Failed to read memory content from fold/"
                );
            }
        }
    }

    // =========================================================================
    // Build Embedding Text
    // =========================================================================

    /// Build text for embedding that includes content + metadata.
    /// The text sent for a memory's embedding: see [`embedding_input`].
    fn build_embedding_text(&self, memory: &Memory, content: &str) -> String {
        embedding_input(memory, content)
    }

    // =========================================================================
    // CRUD Operations
    // =========================================================================

    /// Check if the embedding service is currently usable (providers
    /// configured and the failure breaker closed or optimistic). Used by the
    /// indexer to stall instead of failing files during a provider outage.
    pub async fn embeddings_available(&self) -> bool {
        self.embeddings.is_available().await
    }

    /// Add a memory with automatic analysis and evolution.
    ///
    /// Content storage depends on source:
    /// - Agent (or None): content stored in fold/ directory, SQLite content is NULL
    /// - File/Git: content (LLM summary) stored in SQLite, nothing written to fold/
    pub async fn add(
        &self,
        project_id: &str,
        project_slug: &str,
        data: MemoryCreate,
        auto_metadata: bool,
    ) -> Result<Memory> {
        self.add_with_indexing_job(project_id, project_slug, None, data, auto_metadata)
            .await
    }

    /// Add an indexed memory and attribute every provider call to its background job.
    pub async fn add_for_indexing_job(
        &self,
        project_id: &str,
        project_slug: &str,
        job_id: &str,
        data: MemoryCreate,
        auto_metadata: bool,
    ) -> Result<Memory> {
        if job_id.trim().is_empty() {
            return Err(Error::InvalidInput(
                "A job ID is required for indexing token accounting".to_string(),
            ));
        }
        self.add_with_indexing_job(project_id, project_slug, Some(job_id), data, auto_metadata)
            .await
    }

    /// Persist an indexer skip marker: a SQLite-only row recording the
    /// content hash and index version of a file with nothing to index.
    ///
    /// Deliberately bypasses `add_with_indexing_job`: no LLM analysis, no
    /// embedding, no Qdrant vector, no evolution. The row exists purely so
    /// change detection skips the file on later passes; semantic search
    /// excludes it (see `Memory::is_index_skip_marker`).
    pub async fn add_index_skip_marker(
        &self,
        project_id: &str,
        memory_id: &str,
        rel_path: &str,
        metadata: HashMap<String, Value>,
    ) -> Result<()> {
        let content_hash = {
            let mut hasher = Sha256::new();
            hasher.update(SKIP_MARKER_CONTENT.as_bytes());
            hex::encode(hasher.finalize())
        };
        let now = Utc::now();
        let memory = Memory {
            id: memory_id.to_string(),
            project_id: project_id.to_string(),
            slug: None,
            memory_type: MemoryType::Codebase.as_str().to_string(),
            source: Some(MemorySource::File.as_str().to_string()),
            content: Some(SKIP_MARKER_CONTENT.to_string()),
            content_hash: Some(content_hash),
            content_storage: None,
            title: None,
            author: None,
            keywords: None,
            tags: None,
            context: None,
            file_path: Some(rel_path.to_string()),
            language: None,
            line_start: None,
            line_end: None,
            status: None,
            assignee: None,
            metadata: Some(serde_json::to_string(&metadata).unwrap()),
            created_at: now,
            updated_at: now,
            retrieval_count: 0,
            last_accessed: None,
        };
        insert_memory_row(&self.db, &memory).await
    }

    /// Delete a single `source = 'file'` marker row by its deterministic id
    /// without touching `source = 'agent'` rows or files on disk.
    ///
    /// Used when a `fold/*.md` file that previously carried an `unreadable` or
    /// `index_failed` marker is imported as an agent memory under its
    /// frontmatter id. Markers carry no Qdrant vector (issue #37), so SQLite
    /// deletion is complete.
    pub(crate) async fn delete_file_marker_by_id(
        &self,
        project_id: &str,
        marker_id: &str,
    ) -> Result<bool> {
        let res = sqlx::query(
            "DELETE FROM memories WHERE id = ? AND project_id = ? AND source = 'file' AND content = ?",
        )
        .bind(marker_id)
        .bind(project_id)
        .bind(SKIP_MARKER_CONTENT)
        .execute(&self.db)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Paths that currently carry an `index_failed` marker for a project.
    ///
    /// Snapshot taken before an index pass starts (issue #48), so the
    /// pass can tell failures it inherited from a previous job apart
    /// from failures it records itself.
    pub async fn list_index_failed_paths(
        &self,
        project_id: &str,
    ) -> Result<std::collections::HashSet<String>> {
        Ok(crate::db::list_index_failed_paths(&self.db, project_id)
            .await?
            .into_iter()
            .collect())
    }

    async fn add_with_indexing_job(
        &self,
        project_id: &str,
        project_slug: &str,
        indexing_job_id: Option<&str>,
        data: MemoryCreate,
        auto_metadata: bool,
    ) -> Result<Memory> {
        // Get project to find root path
        let project = crate::db::get_project(&self.db, project_id).await?;
        let project_root = std::path::PathBuf::from(&project.root_path);

        // Auto-analyse if metadata not provided
        let (keywords, context, tags) =
            if auto_metadata && (data.keywords.is_empty() || data.tags.is_empty()) {
                let analysis = self
                    .analyse_content_with_indexing_job(project_id, indexing_job_id, &data.content)
                    .await?;
                (
                    if data.keywords.is_empty() {
                        analysis.keywords
                    } else {
                        data.keywords.clone()
                    },
                    if data.context.is_none() {
                        Some(analysis.context).filter(|s| !s.is_empty())
                    } else {
                        data.context.clone()
                    },
                    if data.tags.is_empty() {
                        analysis.tags
                    } else {
                        data.tags.clone()
                    },
                )
            } else {
                (
                    data.keywords.clone(),
                    data.context.clone(),
                    data.tags.clone(),
                )
            };

        // Create memory object
        let now = Utc::now();
        let created_at = data.created_at.unwrap_or(now);
        // Fall back to created_at so newly indexed memories don't all get recency 100%
        let updated_at = data.updated_at.unwrap_or(created_at);

        // Compute content hash for deduplication and change detection
        let content_hash = {
            let mut hasher = Sha256::new();
            hasher.update(data.content.as_bytes());
            hex::encode(hasher.finalize())
        };

        // Determine if this is an agent memory or indexed memory
        let is_agent_memory = match data.source {
            Some(MemorySource::File) | Some(MemorySource::Git) => false,
            Some(MemorySource::Agent) | None => true,
        };

        // Only use fold/ directory for agent memories on local (file-source) projects.
        // Remote (github/gitlab) agent memories store content directly in SQLite.
        let uses_fold_storage = is_agent_memory && project.is_local();

        // Generate title if not provided (for agent memories, use LLM)
        let title = if data.title.is_some() {
            data.title.clone()
        } else if is_agent_memory && auto_metadata {
            // Generate a title using LLM
            let generated = self
                .generate_title_with_indexing_job(project_id, indexing_job_id, &data.content)
                .await
                .ok();
            generated.or_else(|| {
                // Fallback: use first line or truncated content
                let first_line = data.content.lines().next().unwrap_or("Untitled");
                Some(first_line.chars().take(50).collect())
            })
        } else {
            None
        };

        // Keep explicitly supplied IDs for indexed and imported memories. Otherwise, derive an ID
        // from the slug or generate a random UUID.
        // Slug IDs are project-scoped so equal slugs in different projects cannot collide.
        // Existing same-project IDs from the previous global scheme remain stable.
        let (memory_id, memory_slug) = if let Some(id) = data.id.clone() {
            (id, data.slug.clone())
        } else if let Some(slug) = data.slug.clone() {
            let id = resolve_slug_memory_id(&self.db, project_id, &slug).await?;
            (id, Some(slug))
        } else {
            (crate::models::new_id(), None)
        };

        let memory = Memory {
            id: memory_id,
            project_id: project_id.to_string(),
            slug: memory_slug,
            memory_type: data.memory_type.as_str().to_string(),
            source: data.source.map(|s| s.as_str().to_string()),
            // For local agent memories: content stored in fold/, SQLite content is NULL
            // For remote agent memories and file/git memories: content stored in SQLite
            content: if uses_fold_storage {
                None
            } else {
                Some(data.content.clone())
            },
            content_hash: Some(content_hash),
            content_storage: if uses_fold_storage {
                Some("fold".to_string())
            } else {
                None
            },
            title,
            author: data.author.clone(),
            keywords: if keywords.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&keywords).unwrap())
            },
            tags: if tags.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&tags).unwrap())
            },
            context,
            file_path: data.file_path.clone(),
            language: data.language.clone(),
            line_start: data.line_start,
            line_end: data.line_end,
            status: data.status.clone(),
            assignee: data.assignee.clone(),
            metadata: if data.metadata.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&data.metadata).unwrap())
            },
            created_at,
            updated_at,
            retrieval_count: 0,
            last_accessed: None,
        };

        // Generate the embedding BEFORE persisting anything. A memory row
        // without a vector is worse than no row at all: it looks indexed,
        // never appears in semantic search, and its content_hash satisfies
        // change detection so nothing ever retries it (issue #39). With the
        // embedding first, a provider outage leaves no state behind and the
        // caller can simply retry.
        let embed_source = data.embedding_content.as_deref().unwrap_or(&data.content);
        let embed_text = self.build_embedding_text(&memory, embed_source);
        let embedding = match indexing_job_id {
            Some(job_id) => {
                self.embeddings
                    .embed_single_for_indexing_job(project_id, job_id, &embed_text)
                    .await?
            }
            None => {
                self.embeddings
                    .embed_single_for_project(project_id, &embed_text)
                    .await?
            }
        };

        // Ensure Qdrant collection exists
        self.qdrant
            .create_collection(project_slug, self.embeddings.dimension().await)
            .await?;

        // Build Qdrant payload
        let mut payload: HashMap<String, Value> = HashMap::new();
        payload.insert("memory_id".to_string(), json!(memory.id));
        payload.insert("project_id".to_string(), json!(memory.project_id));
        payload.insert("type".to_string(), json!(memory.memory_type));
        if let Some(ref t) = memory.title {
            payload.insert("title".to_string(), json!(t));
        }
        if let Some(ref a) = memory.author {
            payload.insert("author".to_string(), json!(a));
        }
        if let Some(ref fp) = memory.file_path {
            payload.insert("file_path".to_string(), json!(fp));
        }
        payload.insert(
            "created_at".to_string(),
            json!(memory.created_at.to_rfc3339()),
        );

        // Store in Qdrant
        self.qdrant
            .upsert(project_slug, &memory.id, embedding.clone(), payload)
            .await?;

        // Vector stored — now persist the durable copies. Failure past this
        // point can leave an orphan vector in Qdrant, which is harmless:
        // search hydration drops hits with no SQLite row, and a retried add
        // or reindex upserts over the same deterministic ID.

        // Only write to fold/ directory for agent memories on local projects
        if uses_fold_storage {
            // Ensure fold directory is initialised
            if !self.fold_storage.is_initialised(&project_root).await {
                info!(
                    project_id = %project_id,
                    project_slug = %project_slug,
                    "Initialising fold directory for project"
                );
                self.fold_storage
                    .init_fold_directory(&project_root, project_id, project_slug, &project.name)
                    .await
                    .map_err(|e| {
                        Error::Internal(format!("Failed to init fold directory: {}", e))
                    })?;
            }

            self.fold_storage
                .write_memory(&project_root, &memory, &data.content)
                .await?;
        }

        // Insert metadata into SQLite (content included for file/git memories)
        self.insert_memory(&memory).await?;

        // Process memory evolution (agentic linking) - only for agent memories
        // File/git memories don't need evolution as they're indexed content
        if is_agent_memory {
            self.process_memory_evolution(
                &memory.id,
                project_id,
                project_slug,
                &project_root,
                &embedding,
                &data.content,
            )
            .await?;
        }

        let source_str = if is_agent_memory { "agent" } else { "indexed" };
        info!(id = %memory.id, memory_type = %memory.memory_type, source = %source_str, "Added memory");

        // Return memory with content populated
        let mut result = memory;
        result.content = Some(data.content);
        Ok(result)
    }

    /// Get a memory by ID with content resolved based on source.
    ///
    /// Content resolution:
    /// - Agent memories: read from fold/ directory
    /// - File/Git memories: content already in SQLite (from indexing)
    pub async fn get(&self, project_id: &str, memory_id: &str) -> Result<Option<Memory>> {
        let memory = sqlx::query_as::<_, Memory>(
            r#"
            SELECT * FROM memories
            WHERE id = ? AND project_id = ?
            "#,
        )
        .bind(memory_id)
        .bind(project_id)
        .fetch_optional(&self.db)
        .await?;

        let mut memory = match memory {
            Some(m) => m,
            None => return Ok(None),
        };

        // A file row the current rules would refuse to index is not
        // returned: it reads as missing (see StoredFileRules).
        if memory.source.as_deref() == Some("file") {
            let rules = self.stored_file_rules(project_id).await?;
            if !rules
                .admits_row(memory.source.as_deref(), memory.file_path.as_deref())
                .await
            {
                return Ok(None);
            }
        }

        // Update access tracking
        let _ = sqlx::query(
            r#"
            UPDATE memories
            SET retrieval_count = retrieval_count + 1,
                last_accessed = datetime('now')
            WHERE id = ?
            "#,
        )
        .bind(memory_id)
        .execute(&self.db)
        .await;

        // Resolve content — for local agent memories, read from fold/
        if let Ok(project) = crate::db::get_project(&self.db, project_id).await {
            let project_root = std::path::PathBuf::from(&project.root_path);
            self.resolve_memory_content(&mut memory, &project, &project_root)
                .await;
        }

        Ok(Some(memory))
    }

    /// Get the content hash for a memory by ID, without updating access tracking.
    ///
    /// Returns None if the memory doesn't exist or has no content hash.
    /// This is a lightweight check used by the indexer to skip unchanged files.
    ///
    /// Note: The DB `content_hash` column stores a hash of the *summary* content,
    /// not the original file content. The original file content hash is stored in
    /// `metadata.content_hash` (JSON). We read from metadata for accurate comparison.
    pub async fn get_content_hash(
        &self,
        project_id: &str,
        memory_id: &str,
    ) -> Result<Option<String>> {
        let row: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT json_extract(metadata, '$.content_hash') FROM memories WHERE id = ? AND project_id = ?",
        )
        .bind(memory_id)
        .bind(project_id)
        .fetch_optional(&self.db)
        .await?;

        Ok(row.and_then(|(hash,)| hash))
    }

    /// List all distinct file paths that have file-source memories.
    ///
    /// Used by orphan cleanup after a full reindex.
    pub async fn list_indexed_file_paths(&self, project_id: &str) -> Result<Vec<String>> {
        crate::db::list_distinct_indexed_file_paths(&self.db, project_id).await
    }

    /// Get the stored content hash and index-format version for a memory.
    ///
    /// Returns `None` when the memory doesn't exist. The version is `None`
    /// when the memory predates versioning — callers treat that as CURRENT
    /// so existing indexes stay intact across upgrades. Only an explicit
    /// older stamp (e.g. set deliberately to trigger a rebuild) re-indexes.
    pub async fn get_index_state(
        &self,
        project_id: &str,
        memory_id: &str,
    ) -> Result<Option<(Option<String>, Option<u32>)>> {
        let row: Option<(Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT json_extract(metadata, '$.content_hash'), json_extract(metadata, '$.index_version') FROM memories WHERE id = ? AND project_id = ?",
        )
        .bind(memory_id)
        .bind(project_id)
        .fetch_optional(&self.db)
        .await?;

        Ok(row.map(|(hash, version)| (hash, version.map(|v| v.max(0) as u32))))
    }

    /// What the indexer needs to decide about a file now over the size
    /// cap: the stored content hash, whether the row is a skip marker, and
    /// the `over_cap_checked` stamp of an earlier pass. `None` when the
    /// file has no `source = 'file'` row.
    pub async fn get_over_cap_state(
        &self,
        project_id: &str,
        memory_id: &str,
    ) -> Result<Option<OverCapState>> {
        let sql = format!(
            "SELECT json_extract(metadata, '$.content_hash'), \
                    CASE WHEN COALESCE(content = ?, 0) OR {reasons} THEN 1 ELSE 0 END, \
                    json_extract(metadata, '$.over_cap_checked.hash') \
             FROM memories WHERE id = ? AND project_id = ? AND source = 'file'",
            reasons = skip_marker_reason_tests("metadata").join(" OR "),
        );
        let row: Option<(Option<String>, i64, Option<String>)> = sqlx::query_as(&sql)
            .bind(SKIP_MARKER_CONTENT)
            .bind(memory_id)
            .bind(project_id)
            .fetch_optional(&self.db)
            .await?;
        Ok(
            row.map(|(content_hash, is_marker, checked_hash)| OverCapState {
                content_hash,
                is_marker: is_marker != 0,
                checked_hash,
            }),
        )
    }

    /// Record on a file's summary row that the file is over the size cap
    /// but unchanged since it was indexed, so later passes need not read
    /// it again.
    ///
    /// Touches only the `over_cap_checked` key of the metadata: the
    /// content, the `content_hash`, the vector and `updated_at` stay as
    /// they are, so change detection and the heal still see the row as the
    /// indexed one.
    pub async fn stamp_over_cap_checked(
        &self,
        project_id: &str,
        memory_id: &str,
        checked_hash: &str,
        file_size: u64,
        max_file_bytes: u64,
    ) -> Result<()> {
        let stamp = json!({
            "hash": checked_hash,
            "file_size": file_size,
            "max_file_bytes": max_file_bytes,
        });
        sqlx::query(
            "UPDATE memories SET metadata = json_set(COALESCE(metadata, '{}'), \
                 '$.over_cap_checked', json(?)) \
             WHERE id = ? AND project_id = ? AND source = 'file'",
        )
        .bind(stamp.to_string())
        .bind(memory_id)
        .bind(project_id)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Look up reusable LLM summaries across all projects by source content
    /// hash, language, and exact chunk line ranges (any `index_version`).
    ///
    /// Uses `idx_memories_meta_content_hash` to find the newest source file
    /// holding a complete set of non-empty summaries for `expected_chunk_ranges`,
    /// then loads only that file's rows and verifies both chunk line boundaries
    /// and summary integrity (`sha256(content) == content_hash`).
    ///
    /// `expected_section_hashes` are the hashes of the chunks' own text. A row
    /// that recorded one must hold the same; for an older row the line range
    /// has to be enough, so none is reused when two chunks share a range (one
    /// long line in pieces), since its pieces may have been other ones.
    pub async fn find_reusable_file_summary(
        &self,
        content_hash: &str,
        language: &str,
        expected_chunk_ranges: &[(i32, i32)],
        expected_section_hashes: &[String],
        exclude_project_id: &str,
        exclude_file_path: &str,
    ) -> Result<Option<ReusedFileSummary>> {
        let expected_chunks = expected_chunk_ranges.len();
        if expected_chunks == 0 {
            return Ok(None);
        }
        let expected_i64 = expected_chunks as i64;

        let source: Option<(String, String)> = sqlx::query_as(
            r#"
            SELECT project_id, file_path
            FROM memories
            WHERE json_extract(metadata, '$.content_hash') = ?
              AND type = 'codebase'
              AND source = 'file'
              AND file_path IS NOT NULL
              AND NOT (project_id = ? AND file_path = ?)
              AND COALESCE(language, '') = ?
              AND content IS NOT NULL AND trim(content) != '' AND trim(content) != ?
              AND COALESCE(json_extract(metadata, '$.raw_content'), 0) != 1
              AND COALESCE(json_extract(metadata, '$.index_failed'), 0) != 1
            GROUP BY project_id, file_path
            HAVING COUNT(DISTINCT json_extract(metadata, '$.chunk_index')) = ?
               AND MAX(COALESCE(json_extract(metadata, '$.chunk_index'), -1)) < ?
               AND (? = 1 OR MAX(COALESCE(json_extract(metadata, '$.is_file_summary'), 0)) = 1)
            ORDER BY MAX(updated_at) DESC
            LIMIT 1
            "#,
        )
        .bind(content_hash)
        .bind(exclude_project_id)
        .bind(exclude_file_path)
        .bind(language)
        .bind(SKIP_MARKER_CONTENT)
        .bind(expected_i64)
        .bind(expected_i64)
        .bind(expected_i64)
        .fetch_optional(&self.db)
        .await?;

        let Some((src_project, src_path)) = source else {
            return Ok(None);
        };

        let rows: Vec<Memory> = sqlx::query_as(
            "SELECT * FROM memories WHERE project_id = ? AND file_path = ? \
             AND json_extract(metadata, '$.content_hash') = ? ORDER BY updated_at DESC",
        )
        .bind(&src_project)
        .bind(&src_path)
        .bind(content_hash)
        .fetch_all(&self.db)
        .await?;

        let mut sentinel: Option<(&Memory, Value)> = None;
        let mut chunks: HashMap<usize, &Memory> = HashMap::with_capacity(expected_chunks);
        for row in &rows {
            if row.is_index_skip_marker() {
                continue;
            }
            let Some(meta) = row
                .metadata
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            else {
                continue;
            };
            if meta.get("is_file_summary").and_then(Value::as_bool) == Some(true) {
                sentinel.get_or_insert((row, meta));
            } else if let Some(idx) = meta.get("chunk_index").and_then(Value::as_u64) {
                chunks.entry(idx as usize).or_insert(row);
            }
        }

        let ranges_repeat = expected_chunk_ranges.windows(2).any(|w| w[0] == w[1]);
        let mut chunk_summaries = Vec::with_capacity(expected_chunks);
        for (i, &(line_start, line_end)) in expected_chunk_ranges.iter().enumerate() {
            let Some(r) = chunks.get(&i) else {
                return Ok(None);
            };
            let same_text = match r.metadata_map().get(SECTION_HASH_KEY) {
                Some(stored) => {
                    stored.as_str() == expected_section_hashes.get(i).map(String::as_str)
                }
                None => !ranges_repeat,
            };
            if r.line_start != Some(line_start)
                || r.line_end != Some(line_end)
                || !same_text
                || !summary_content_matches_hash(r)
            {
                return Ok(None);
            }
            chunk_summaries.push((
                r.title.clone().unwrap_or_default(),
                r.content.clone().unwrap_or_default(),
            ));
        }

        let lang = (!language.is_empty()).then(|| language.to_string());
        let file_summary = if let Some((s, meta)) = sentinel {
            if !summary_content_matches_hash(s) {
                return Ok(None);
            }
            CodeSummary {
                title: s.title.clone().unwrap_or_default(),
                summary: s.content.clone().unwrap_or_default(),
                keywords: s.keywords_vec(),
                tags: s.tags_vec(),
                language: lang,
                created_date: meta
                    .get("original_date")
                    .and_then(Value::as_str)
                    .map(String::from),
            }
        } else {
            let (title, summary) = chunk_summaries[0].clone();
            CodeSummary {
                title,
                summary,
                keywords: Vec::new(),
                tags: Vec::new(),
                language: lang,
                created_date: None,
            }
        };

        Ok(Some(ReusedFileSummary {
            file_summary,
            chunk_summaries,
        }))
    }

    /// The summaries this file's stored sections hold, by the hash of the
    /// source text each was made from: `(title, summary)` per hash.
    ///
    /// Empty when a rebuild of the file was asked for (`index_version` 0).
    /// Left out: sections stored before the hash was recorded, sections
    /// stored without a summary, and rows whose summary no longer matches
    /// the `content_hash` written with it.
    pub async fn section_summaries_by_source_hash(
        &self,
        project_id: &str,
        file_path: &str,
        language: &str,
    ) -> Result<HashMap<String, (String, String)>> {
        let rows: Vec<Memory> = sqlx::query_as(
            "SELECT * FROM memories WHERE project_id = ? AND file_path = ? \
             AND type = 'codebase' AND source = 'file' AND COALESCE(language, '') = ?",
        )
        .bind(project_id)
        .bind(file_path)
        .bind(language)
        .fetch_all(&self.db)
        .await?;

        let mut summaries = HashMap::new();
        for row in &rows {
            let metadata = row.metadata_map();
            let version = metadata.get("index_version").and_then(Value::as_u64);
            if format_rebuild_requested(version.map(|v| v as u32)) {
                return Ok(HashMap::new());
            }
            let Some(source_hash) = metadata.get(SECTION_HASH_KEY).and_then(Value::as_str) else {
                continue;
            };
            let summary = row.content.as_deref().unwrap_or_default();
            // A section without a summary stores its source text instead.
            if summary.trim().is_empty()
                || row.content_hash.as_deref() == Some(source_hash)
                || !summary_content_matches_hash(row)
            {
                continue;
            }
            summaries.insert(
                source_hash.to_string(),
                (row.title.clone().unwrap_or_default(), summary.to_string()),
            );
        }
        Ok(summaries)
    }

    /// Get a memory without updating access tracking (for internal use).
    async fn get_without_tracking(
        &self,
        project_id: &str,
        memory_id: &str,
    ) -> Result<Option<Memory>> {
        let memory = sqlx::query_as::<_, Memory>(
            r#"
            SELECT * FROM memories
            WHERE id = ? AND project_id = ?
            "#,
        )
        .bind(memory_id)
        .bind(project_id)
        .fetch_optional(&self.db)
        .await?;

        Ok(memory)
    }

    /// List memories with optional filters.
    pub async fn list(
        &self,
        project_id: &str,
        memory_type: Option<MemoryType>,
        author: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Memory>> {
        let mut query = String::from(
            r#"
            SELECT * FROM memories
            WHERE project_id = ?
            "#,
        );

        if memory_type.is_some() {
            query.push_str(" AND type = ?");
        }
        if author.is_some() {
            query.push_str(" AND author = ?");
        }

        query.push_str(" ORDER BY created_at DESC LIMIT ? OFFSET ?");

        let mut q = sqlx::query_as::<_, Memory>(&query).bind(project_id);

        if let Some(mt) = memory_type {
            q = q.bind(mt.as_str());
        }
        if let Some(a) = author {
            q = q.bind(a);
        }

        q = q.bind(limit).bind(offset);

        let memories = q.fetch_all(&self.db).await?;

        Ok(memories)
    }

    /// List memories with content resolved based on source.
    ///
    /// Content resolution:
    /// - File/Git memories: content already in SQLite
    /// - Agent memories: read from fold/ directory
    pub async fn list_with_content(
        &self,
        project_id: &str,
        _project_slug: &str,
        memory_type: Option<MemoryType>,
        author: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Memory>> {
        let mut memories = self
            .list(project_id, memory_type, author, limit, offset)
            .await?;

        // Resolve content for memories that need it (local agent memories from fold/)
        if let Ok(project) = crate::db::get_project(&self.db, project_id).await {
            let project_root = std::path::PathBuf::from(&project.root_path);
            for memory in &mut memories {
                self.resolve_memory_content(memory, &project, &project_root)
                    .await;
            }
        }

        Ok(memories)
    }

    /// Update a memory.
    ///
    /// Content handling depends on source:
    /// - Agent memories: content stored in fold/ directory
    /// - File/Git memories: content stored in SQLite
    pub async fn update(
        &self,
        project_id: &str,
        project_slug: &str,
        memory_id: &str,
        update: MemoryUpdate,
    ) -> Result<Memory> {
        // Get existing memory
        let existing = self
            .get(project_id, memory_id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("Memory {}", memory_id)))?;

        let project = crate::db::get_project(&self.db, project_id).await?;
        let project_root = std::path::PathBuf::from(&project.root_path);

        // Determine if this is an agent memory and whether it uses fold/ storage.
        // Only agent memories may be updated; file and git memories are managed
        // by the indexer (matching MCP execute_memory_update and preventing
        // user edits to indexed summaries from leaking across projects).
        let source = existing.source.as_deref().unwrap_or("agent");
        if source != "agent" {
            return Err(Error::Validation(format!(
                "Cannot update {} memory. Only agent memories can be updated. File and git memories are managed by the indexer.",
                source
            )));
        }
        let is_agent_memory = true;
        let uses_fold_storage = is_agent_memory && project.is_local();

        // Get current content based on storage location
        let current_content = if uses_fold_storage {
            // Local agent memories: read from fold/
            self.fold_storage
                .read_memory(&project_root, memory_id)
                .await
                .map(|(_, c)| c)
                .unwrap_or_default()
        } else {
            // Remote agent memories and file/git memories: content in SQLite
            existing.content.clone().unwrap_or_default()
        };

        // Determine new content
        let new_content = update.content.clone().unwrap_or(current_content);

        // Build update values
        let now = Utc::now();
        let title = update.title.or(existing.title.clone());
        let keywords = update
            .keywords
            .map(|k| serde_json::to_string(&k).unwrap())
            .or(existing.keywords.clone());
        let tags = update
            .tags
            .map(|t| serde_json::to_string(&t).unwrap())
            .or(existing.tags.clone());
        let context = update.context.or(existing.context.clone());
        let status = update.status.or(existing.status.clone());
        let assignee = update.assignee.or(existing.assignee.clone());
        let metadata = update
            .metadata
            .map(|m| serde_json::to_string(&m).unwrap())
            .or(existing.metadata.clone());

        // For fold/-backed memories, content stays in fold/ (not SQLite)
        // For everything else (remote agent + file/git), content goes to SQLite
        let content_for_db = if uses_fold_storage {
            None
        } else {
            Some(new_content.clone())
        };

        // Update metadata (and content for file/git) in SQLite
        sqlx::query(
            r#"
            UPDATE memories
            SET title = ?,
                keywords = ?,
                tags = ?,
                context = ?,
                status = ?,
                assignee = ?,
                metadata = ?,
                content = ?,
                updated_at = ?
            WHERE id = ? AND project_id = ?
            "#,
        )
        .bind(&title)
        .bind(&keywords)
        .bind(&tags)
        .bind(&context)
        .bind(&status)
        .bind(&assignee)
        .bind(&metadata)
        .bind(&content_for_db)
        .bind(now)
        .bind(memory_id)
        .bind(project_id)
        .execute(&self.db)
        .await?;

        // Build updated memory struct
        let updated = Memory {
            content: Some(new_content.clone()),
            title: title.clone(),
            keywords: keywords.clone(),
            tags: tags.clone(),
            context: context.clone(),
            updated_at: now,
            status,
            assignee,
            metadata,
            ..existing
        };

        // Only update fold/ file for local agent memories
        if uses_fold_storage {
            self.fold_storage
                .write_memory(&project_root, &updated, &new_content)
                .await?;
        }

        // Re-embed with new content
        let embed_text = self.build_embedding_text(&updated, &new_content);
        let embedding = self
            .embeddings
            .embed_single_for_project(project_id, &embed_text)
            .await?;

        let mut payload: HashMap<String, Value> = HashMap::new();
        payload.insert("memory_id".to_string(), json!(updated.id));
        payload.insert("project_id".to_string(), json!(updated.project_id));
        payload.insert("type".to_string(), json!(updated.memory_type));
        if let Some(ref t) = updated.title {
            payload.insert("title".to_string(), json!(t));
        }
        if let Some(ref a) = updated.author {
            payload.insert("author".to_string(), json!(a));
        }
        if let Some(ref fp) = updated.file_path {
            payload.insert("file_path".to_string(), json!(fp));
        }
        payload.insert(
            "created_at".to_string(),
            json!(updated.created_at.to_rfc3339()),
        );

        self.qdrant
            .upsert(project_slug, &updated.id, embedding, payload)
            .await?;

        debug!(id = %memory_id, "Updated memory");

        Ok(updated)
    }

    /// Delete a memory.
    pub async fn delete(
        &self,
        project_id: &str,
        project_slug: &str,
        memory_id: &str,
    ) -> Result<()> {
        let project = crate::db::get_project(&self.db, project_id).await?;
        let project_root = std::path::PathBuf::from(&project.root_path);

        // Delete from SQLite
        let result = sqlx::query(
            r#"
            DELETE FROM memories
            WHERE id = ? AND project_id = ?
            "#,
        )
        .bind(memory_id)
        .bind(project_id)
        .execute(&self.db)
        .await?;

        if result.rows_affected() == 0 {
            return Err(Error::NotFound(format!("Memory {}", memory_id)));
        }

        // Delete from Qdrant
        self.qdrant.delete(project_slug, memory_id).await?;

        // Delete from fold/ (only for local projects)
        if project.is_local() {
            if let Err(e) = self
                .fold_storage
                .delete_memory(&project_root, memory_id)
                .await
            {
                warn!(error = %e, memory_id = %memory_id, "Failed to delete memory file (may not exist)");
            }
        }

        // Delete related links
        sqlx::query(
            r#"
            DELETE FROM memory_links
            WHERE source_id = ? OR target_id = ?
            "#,
        )
        .bind(memory_id)
        .bind(memory_id)
        .execute(&self.db)
        .await?;

        debug!(id = %memory_id, "Deleted memory");

        Ok(())
    }

    /// Delete all memories for a given file path (summary + chunks).
    ///
    /// Used when a file changes and needs to be re-indexed from scratch.
    /// Cleans up both SQLite and Qdrant vectors.
    pub async fn delete_by_file_path(
        &self,
        project_id: &str,
        project_slug: &str,
        file_path: &str,
    ) -> Result<usize> {
        // Delete from SQLite, get back the IDs for Qdrant cleanup
        let deleted_ids =
            crate::db::delete_memories_by_file_path(&self.db, project_id, file_path).await?;

        let count = deleted_ids.len();
        if count == 0 {
            return Ok(0);
        }

        // Delete each from Qdrant
        for id in &deleted_ids {
            if let Err(e) = self.qdrant.delete(project_slug, id).await {
                warn!(
                    memory_id = %id,
                    error = %e,
                    "Failed to delete vector from Qdrant (non-fatal)"
                );
            }
        }

        debug!(
            file_path = %file_path,
            deleted = count,
            "Deleted all memories for file path"
        );

        Ok(count)
    }

    /// Delete a file's memories while keeping its `index_failed` marker.
    ///
    /// The indexer's re-attempt paths clear a file's old rows before
    /// rebuilding them. Clearing the failure marker there too is the
    /// durability hole issue #48 was reopened for: an attempt interrupted
    /// between the delete and any outcome leaves neither marker nor rows,
    /// so the next pass's pre-walk snapshot forgets the path and the job
    /// retries into the same LLM spend. This variant keeps the marker row
    /// until a resolution replaces it — the real indexed rows on success
    /// (they upsert over the marker's deterministic id), a rewritten
    /// marker via `mark_file_failed` on failure. Markers carry no Qdrant
    /// vector (issue #37), so the kept row leaves no stale points; every
    /// deleted row still has its vector purged here.
    pub async fn delete_by_file_path_keeping_failure_marker(
        &self,
        project_id: &str,
        project_slug: &str,
        file_path: &str,
    ) -> Result<usize> {
        let deleted_ids = crate::db::delete_memories_by_file_path_except_index_failed(
            &self.db, project_id, file_path,
        )
        .await?;

        let count = deleted_ids.len();
        if count == 0 {
            return Ok(0);
        }

        for id in &deleted_ids {
            if let Err(e) = self.qdrant.delete(project_slug, id).await {
                warn!(
                    memory_id = %id,
                    error = %e,
                    "Failed to delete vector from Qdrant (non-fatal)"
                );
            }
        }

        debug!(
            file_path = %file_path,
            deleted = count,
            "Deleted file memories, keeping any index-failure marker"
        );

        Ok(count)
    }

    /// One-time healing sweep: remove Qdrant vectors that were mistakenly
    /// created for indexer skip markers (issue #37). The SQLite rows stay —
    /// change detection needs them — only the vectors go.
    ///
    /// Returns the number of vectors removed. Returns `Err` when any
    /// project's deletion failed (e.g. Qdrant unreachable) so the caller
    /// can leave its run-once flag unset and retry on a later startup.
    pub async fn purge_skip_marker_vectors(&self) -> Result<u64> {
        // The content match alone catches every marker. The per-reason
        // tests stay as a second, explicit net so a marker whose content
        // string drifted is still found, and so adding a reason to
        // SKIP_MARKER_REASONS cannot quietly leave one behind.
        let sql = format!(
            "SELECT m.id, p.slug
             FROM memories m
             JOIN projects p ON p.id = m.project_id
             WHERE m.content = ? OR {reasons}",
            reasons = skip_marker_reason_tests("m.metadata").join(" OR "),
        );
        let rows: Vec<(String, String)> = sqlx::query_as(&sql)
            .bind(SKIP_MARKER_CONTENT)
            .fetch_all(&self.db)
            .await?;

        if rows.is_empty() {
            return Ok(0);
        }

        let mut by_project: HashMap<String, Vec<String>> = HashMap::new();
        for (id, slug) in rows {
            by_project.entry(slug).or_default().push(id);
        }

        let mut purged = 0u64;
        let mut failures = 0u64;
        for (slug, ids) in by_project {
            // `collection_info` errors only when Qdrant is unreachable; a
            // project that was never embedded reports exists=false and has
            // nothing to purge.
            match self.qdrant.collection_info(&slug).await {
                Ok(info) if !info.exists => continue,
                Ok(_) => {}
                Err(e) => {
                    failures += 1;
                    warn!(project = %slug, error = %e, "Skip-marker purge: Qdrant unreachable");
                    continue;
                }
            }
            let count = ids.len() as u64;
            match self.qdrant.delete_batch(&slug, ids).await {
                Ok(()) => purged += count,
                Err(e) => {
                    failures += 1;
                    warn!(project = %slug, error = %e, "Skip-marker purge: failed to delete vectors");
                }
            }
        }

        if failures > 0 {
            return Err(Error::VectorStore(format!(
                "Skip-marker vector purge incomplete: {} project(s) failed",
                failures
            )));
        }
        Ok(purged)
    }

    /// Rows a heal considers: every memory except indexer skip markers,
    /// which have no vector by design.
    async fn list_non_marker_rows(
        &self,
        project_id: &str,
    ) -> Result<Vec<(String, Option<String>, Option<String>)>> {
        // The content test alone would do it; the per-reason tests stay
        // explicit so a marker whose content drifted is never queued for
        // embedding, and so a reason added to SKIP_MARKER_REASONS is
        // covered here without a second edit.
        let sql = format!(
            "SELECT id, file_path, source FROM memories
             WHERE project_id = ?
               AND (content IS NULL OR content != ?)
               AND NOT ({reasons})",
            reasons = skip_marker_reason_tests("metadata").join(" OR "),
        );
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(&sql)
            .bind(project_id)
            .bind(SKIP_MARKER_CONTENT)
            .fetch_all(&self.db)
            .await?;
        Ok(rows)
    }

    /// Every vector id in the project's collection; `None` when the
    /// collection does not exist (nothing was ever embedded).
    async fn list_vector_ids(&self, slug: &str) -> Result<Option<HashSet<String>>> {
        if !self.qdrant.collection_info(slug).await?.exists {
            return Ok(None);
        }
        let mut ids: HashSet<String> = HashSet::new();
        let mut offset: Option<String> = None;
        loop {
            let (page, next) = self.qdrant.scroll(slug, 1000, offset, None).await?;
            ids.extend(page.into_iter().map(|p| p.id));
            match next {
                Some(n) => offset = Some(n),
                None => break,
            }
        }
        Ok(Some(ids))
    }

    /// Read-only scan for memories whose vector never reached Qdrant
    /// (issue #39 damage: rows that look indexed, never match search, and
    /// satisfy change detection). Reports per-project counts so an
    /// operator can see what a heal would touch before anything is spent
    /// (issue #42). Errors when Qdrant is unreachable so a run-once caller
    /// can retry on a later startup.
    pub async fn scan_missing_embeddings(&self) -> Result<Vec<MissingEmbeddingsScan>> {
        let projects: Vec<(String, String)> = sqlx::query_as("SELECT id, slug FROM projects")
            .fetch_all(&self.db)
            .await?;

        let mut scans = Vec::new();
        for (project_id, slug) in projects {
            let rows = self.list_non_marker_rows(&project_id).await?;
            if rows.is_empty() {
                continue;
            }
            let vector_ids = self.list_vector_ids(&slug).await?;
            let missing: Vec<&(String, Option<String>, Option<String>)> = rows
                .iter()
                .filter(|(id, _, _)| !vector_ids.as_ref().is_some_and(|v| v.contains(id)))
                .collect();
            if missing.is_empty() {
                continue;
            }
            let files: HashSet<&str> = missing
                .iter()
                .filter(|(_, _, source)| source.as_deref() == Some("file"))
                .filter_map(|(_, file_path, _)| file_path.as_deref())
                .collect();
            scans.push(MissingEmbeddingsScan {
                project_id,
                slug,
                missing_rows: missing.len() as u64,
                files_affected: files.len() as u64,
                total_rows: rows.len() as u64,
            });
        }
        Ok(scans)
    }

    /// Heal one project's missing vectors in place, attributing embedding
    /// usage to `job_id`. No LLM call is made: a row's stored content is
    /// its summary (or its raw text), and for chunks the file is re-cut
    /// with the indexer's chunker, so each input is the one a fresh index
    /// of the file would send, under the same byte bound. A chunk whose file
    /// changed since indexing, whose file is missing or unreadable, or whose
    /// re-cut chunk does not match the row is deferred to the regular index
    /// pass rather than embedded against the wrong text. The job's cancel
    /// and project pause are read before each row; on either the heal
    /// stops with `interrupted` set. `progress` receives (rows handled,
    /// rows failed). An `EmbeddingUnavailable` error is returned unchanged
    /// so the job worker can pause the job.
    pub async fn heal_project_embeddings<F>(
        &self,
        guard: &IndexGuard,
        origin: WorkOrigin,
        project_id: &str,
        job_id: &str,
        progress: F,
    ) -> Result<HealProjectReport>
    where
        F: FnMut(u64, u64) + Send,
    {
        let project = db::get_project(&self.db, project_id).await?;
        let slug = project.slug.clone();

        let rows = self.list_non_marker_rows(project_id).await?;
        let vector_ids = self.list_vector_ids(&slug).await?;
        let mut missing: Vec<(String, Option<String>, Option<String>)> = rows
            .into_iter()
            .filter(|(id, _, _)| !vector_ids.as_ref().is_some_and(|v| v.contains(id)))
            .collect();
        // Group rows by file so each source file is read and hashed once.
        missing.sort_by(|a, b| a.1.cmp(&b.1));

        self.heal_missing_rows(guard, origin, &project, missing, job_id, progress)
            .await
    }

    /// The spending half of the heal: one guard check for the whole pass,
    /// then the rows.
    ///
    /// Split from the scan above so the refusal path can be exercised
    /// without a vector store (issue #54), and so the guard sees the real
    /// row count rather than an estimate.
    async fn heal_missing_rows<F>(
        &self,
        guard: &IndexGuard,
        origin: WorkOrigin,
        project: &db::Project,
        missing: Vec<(String, Option<String>, Option<String>)>,
        job_id: &str,
        mut progress: F,
    ) -> Result<HealProjectReport>
    where
        F: FnMut(u64, u64) + Send,
    {
        let project_root = std::path::PathBuf::from(&project.root_path);
        let slug = project.slug.clone();
        let project_id = project.id.as_str();

        let mut report = HealProjectReport {
            rows_missing: missing.len() as u64,
            ..Default::default()
        };
        if missing.is_empty() {
            return Ok(report);
        }

        // Issue #54: one question for the whole pass, before the first
        // embedding call. A heal against a provider that is failing would
        // otherwise grind row by row, spending a call per row to learn the
        // same answer; above the bound it would re-embed more than fold
        // may start on its own.
        let verdict = guard
            .check(
                GuardRequest::self_initiated(
                    IndexPath::HealJob,
                    ScopeEstimate::Rows {
                        rows: report.rows_missing,
                    },
                    ProviderNeeds::Embedding,
                )
                .with_origin(origin)
                .for_project(project_id, &slug),
            )
            .await;
        if let Some(reason) = verdict.into_refusal() {
            report.guard_refusal = Some(reason);
            return Ok(report);
        }

        self.qdrant
            .create_collection(&slug, self.embeddings.dimension().await)
            .await?;

        let mut current_file: Option<(String, Option<SourceFile>)> = None;
        let mut files_deferred: HashSet<String> = HashSet::new();

        for (i, (id, file_path, source)) in missing.iter().enumerate() {
            // A cancel or a project pause stops the heal before the next
            // row, not at the next job: the same one-row read the indexer's
            // stop signal uses. The job worker turns the stop into the
            // job's cancelled or paused state; a resumed heal rescans and
            // skips the rows that already have vectors.
            if !matches!(
                db::job_run_control(&self.db, job_id).await?,
                db::JobRunControl::Continue
            ) {
                report.interrupted = true;
                break;
            }

            let mut memory = match self.get_without_tracking(project_id, id).await? {
                Some(m) => m,
                None => continue,
            };
            self.resolve_memory_content(&mut memory, project, &project_root)
                .await;

            let is_file_row = source.as_deref() == Some("file") && file_path.is_some();
            let embed_source = if is_file_row {
                let path = file_path.clone().expect("checked above");
                if current_file.as_ref().map_or(true, |(p, _)| p != &path) {
                    let snapshot = SourceFile::load(&project_root, &path).await;
                    current_file = Some((path.clone(), snapshot));
                }
                let snapshot = current_file.as_mut().and_then(|(_, s)| s.as_mut());
                if let Some(snapshot) = snapshot {
                    let metadata = memory.metadata_map();
                    if metadata.contains_key("chunk_index") {
                        let row_hash = metadata.get("content_hash").and_then(|v| v.as_str());
                        snapshot
                            .ensure_chunks(&path, row_hash, row_index_version(&metadata))
                            .await;
                    }
                }
                let snapshot = current_file.as_ref().and_then(|(_, s)| s.as_ref());
                match rebuild_file_embed_source(&memory, snapshot) {
                    Some(text) => text,
                    None => {
                        report.deferred += 1;
                        files_deferred.insert(path);
                        continue;
                    }
                }
            } else {
                // A commit row is embedded from its message alone at index
                // time (the stored content adds a header and the file
                // list); send the heal the same text when the commit
                // record still holds it.
                let commit_message = if memory.memory_type == MemoryType::Commit.as_str() {
                    self.commit_message_for_memory(project_id, &memory.id)
                        .await?
                } else {
                    None
                };
                let text = commit_message
                    .as_deref()
                    .filter(|c| !c.trim().is_empty())
                    .or_else(|| memory.content.as_deref().filter(|c| !c.trim().is_empty()));
                match text {
                    Some(c) => bounded_embedding_text(c, "", EMBED_INPUT_BYTE_BUDGET).0,
                    None => {
                        warn!(memory_id = %id, "Embedding heal: no content to re-embed, skipping");
                        report.failed += 1;
                        continue;
                    }
                }
            };

            let embed_text = self.build_embedding_text(&memory, &embed_source);
            let embedding = match self
                .embeddings
                .embed_single_for_indexing_job(project_id, job_id, &embed_text)
                .await
            {
                Ok(e) => e,
                Err(e @ Error::EmbeddingUnavailable(_)) => return Err(e),
                Err(e) => {
                    warn!(memory_id = %id, error = %e, "Embedding heal: embed failed");
                    report.failed += 1;
                    continue;
                }
            };

            match self
                .qdrant
                .upsert(&slug, &memory.id, embedding, vector_payload(&memory))
                .await
            {
                Ok(()) => report.reembedded += 1,
                Err(e) => {
                    warn!(memory_id = %id, error = %e, "Embedding heal: vector upsert failed");
                    report.failed += 1;
                }
            }

            if (i + 1) % 10 == 0 || i + 1 == missing.len() {
                progress(report.reembedded + report.deferred, report.failed);
            }
        }

        report.files_deferred = files_deferred.len() as u64;
        Ok(report)
    }

    /// The message of the commit a commit memory was indexed from, as
    /// recorded in `git_commits`: the text the commit indexer embedded.
    async fn commit_message_for_memory(
        &self,
        project_id: &str,
        memory_id: &str,
    ) -> Result<Option<String>> {
        let message: Option<String> = sqlx::query_scalar(
            "SELECT message FROM git_commits \
             WHERE project_id = ? AND summary_memory_id = ? LIMIT 1",
        )
        .bind(project_id)
        .bind(memory_id)
        .fetch_optional(&self.db)
        .await?;
        Ok(message)
    }

    /// Flush all memories whose file_path matches a regex pattern.
    ///
    /// Queries distinct file paths for the project, filters with the regex,
    /// then deletes each matching path's memories from SQLite and Qdrant.
    /// Cleans up orphaned memory_links afterwards.
    ///
    /// If `dry_run` is true, returns matched paths and estimated counts
    /// without deleting anything.
    ///
    /// Returns (total_memories_deleted, matched_file_paths).
    pub async fn flush_by_pattern(
        &self,
        project_id: &str,
        project_slug: &str,
        pattern: &str,
        dry_run: bool,
    ) -> Result<(usize, Vec<String>)> {
        // Compile the regex
        let re = regex::Regex::new(pattern)
            .map_err(|e| Error::Validation(format!("Invalid regex pattern: {}", e)))?;

        // Get all distinct file paths for this project
        let rows: Vec<(String,)> = sqlx::query_as(
            r#"
            SELECT DISTINCT file_path FROM memories
            WHERE project_id = ? AND file_path IS NOT NULL
            "#,
        )
        .bind(project_id)
        .fetch_all(&self.db)
        .await?;

        // Filter paths matching the regex
        let matched_paths: Vec<String> = rows
            .into_iter()
            .map(|(path,)| path)
            .filter(|path| re.is_match(path))
            .collect();

        if matched_paths.is_empty() {
            return Ok((0, vec![]));
        }

        if dry_run {
            // Count memories that would be deleted without actually deleting
            let mut total = 0usize;
            for path in &matched_paths {
                let (count,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM memories WHERE project_id = ? AND file_path = ?",
                )
                .bind(project_id)
                .bind(path)
                .fetch_one(&self.db)
                .await?;
                total += count as usize;
            }
            return Ok((total, matched_paths));
        }

        // Delete memories for each matching path
        let mut total_deleted = 0usize;
        for path in &matched_paths {
            let count = self
                .delete_by_file_path(project_id, project_slug, path)
                .await?;
            total_deleted += count;
        }

        // Clean up orphaned memory_links (delete_by_file_path does not remove links)
        if total_deleted > 0 {
            sqlx::query(
                r#"
                DELETE FROM memory_links
                WHERE project_id = ?
                  AND (source_id NOT IN (SELECT id FROM memories)
                    OR target_id NOT IN (SELECT id FROM memories))
                "#,
            )
            .bind(project_id)
            .execute(&self.db)
            .await?;
        }

        info!(
            pattern = %pattern,
            files = matched_paths.len(),
            memories = total_deleted,
            "Flushed memories by file pattern"
        );

        Ok((total_deleted, matched_paths))
    }

    // =========================================================================
    // Search Methods
    // =========================================================================

    /// Simple search without memory type filter.
    ///
    /// Convenience method for API compatibility.
    pub async fn search(
        &self,
        project_id: &str,
        project_slug: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemorySearchResult>> {
        self.search_with_type(project_id, project_slug, query, None, limit)
            .await
    }

    /// Search while attributing the semantic query to an indexing job.
    pub async fn search_for_indexing_job(
        &self,
        project_id: &str,
        project_slug: &str,
        job_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemorySearchResult>> {
        self.search_inner(
            project_id,
            project_slug,
            query,
            limit,
            None,
            None,
            Some(job_id),
        )
        .await
    }

    /// Search memories using semantic similarity with optional type filter.
    ///
    /// Applies decay-weighted scoring: blends vector similarity with memory strength
    /// based on recency and access frequency (ACT-R inspired decay model).
    pub async fn search_with_type(
        &self,
        project_id: &str,
        project_slug: &str,
        query: &str,
        memory_type: Option<MemoryType>,
        limit: usize,
    ) -> Result<Vec<MemorySearchResult>> {
        let filter = memory_type.map(|mt| SearchFilter::new().with_type(mt.as_str()));
        self.search_inner(project_id, project_slug, query, limit, filter, None, None)
            .await
    }

    /// Search memories restricted to a memory source (file/git/agent).
    ///
    /// The source is pushed down into the vector search as a `type` filter so
    /// the top-K candidates are drawn from the requested source, rather than
    /// being selected globally and filtered afterwards (which starves minority
    /// sources - e.g. git commits in a file-heavy project - out of the
    /// candidate set before the filter ever runs).
    ///
    /// Git/commit search also uses a gentle recency decay: commits are
    /// intrinsically time-ordered, but the default 30-day half-life buries
    /// older commits across a repo's multi-month history, so a long half-life
    /// plus a small weight keeps recency as a near-tie breaker only.
    pub async fn search_by_source(
        &self,
        project_id: &str,
        project_slug: &str,
        query: &str,
        limit: usize,
        source: Option<MemorySource>,
    ) -> Result<Vec<MemorySearchResult>> {
        self.search_filtered(
            project_id,
            project_slug,
            query,
            limit,
            MemorySearchFilters {
                source,
                ..Default::default()
            },
        )
        .await
    }

    /// Search memories with candidate filters applied before vector top-K.
    pub async fn search_filtered(
        &self,
        project_id: &str,
        project_slug: &str,
        query: &str,
        limit: usize,
        filters: MemorySearchFilters,
    ) -> Result<Vec<MemorySearchResult>> {
        // Map source -> the memory `type` stored in the vector payload. Git
        // memories are commits (PRs are not synced yet); file memories are
        // codebase chunks. Agent memories span many types, so they keep the
        // unfiltered path and rely on the caller's post-filter.
        let (mut filter, decay_override) = match filters.source {
            Some(MemorySource::Git) => (
                Some(SearchFilter::new().with_type("commit")),
                Some((COMMIT_HALF_LIFE_DAYS, COMMIT_STRENGTH_WEIGHT)),
            ),
            Some(MemorySource::File) => (Some(SearchFilter::new().with_type("codebase")), None),
            _ => (None, None),
        };

        if filters.has_date_range() {
            let memory_ids = db::list_memory_ids_by_date_range(
                &self.db,
                project_id,
                filters.created_after.as_deref(),
                filters.created_before.as_deref(),
                filters.updated_after.as_deref(),
                filters.updated_before.as_deref(),
            )
            .await?;

            if memory_ids.is_empty() {
                return Ok(Vec::new());
            }

            filter = Some(filter.unwrap_or_default().with_memory_ids(memory_ids));
        }

        self.search_inner(
            project_id,
            project_slug,
            query,
            limit,
            filter,
            decay_override,
            None,
        )
        .await
    }

    /// Core semantic search: embed the query, run a (optionally payload-filtered)
    /// vector search, blend each hit's similarity with ACT-R decay strength,
    /// re-rank, and truncate. `decay_override` supplies `(half_life_days,
    /// strength_weight)`; when `None` the project's configured decay is used.
    async fn search_inner(
        &self,
        project_id: &str,
        project_slug: &str,
        query: &str,
        limit: usize,
        filter: Option<SearchFilter>,
        decay_override: Option<(f64, f64)>,
        indexing_job_id: Option<&str>,
    ) -> Result<Vec<MemorySearchResult>> {
        // Generate query embedding using search-priority providers
        let embedding = match indexing_job_id {
            Some(job_id) => {
                self.embeddings
                    .embed_single_for_indexing_job(project_id, job_id, query)
                    .await?
            }
            None => {
                self.embeddings
                    .embed_single_for_search_for_project(project_id, query)
                    .await?
            }
        };

        // Search in Qdrant - fetch more results to allow for re-ranking
        let fetch_limit = (limit * 2).min(100);
        let vector_results = self
            .qdrant
            .search(project_slug, embedding, fetch_limit, filter)
            .await?;

        let project = crate::db::get_project(&self.db, project_id).await?;
        let project_root = std::path::PathBuf::from(&project.root_path);

        // Decay config: explicit override (e.g. gentle decay for commits) or
        // the project's configured settings (or defaults). The recency floor
        // (how far strength decays before it plateaus) always comes from the
        // project config so the bounded-curve shape is consistent.
        let (half_life, strength_weight) = decay_override.unwrap_or_else(|| {
            (
                project
                    .decay_half_life_days
                    .unwrap_or(DEFAULT_HALF_LIFE_DAYS),
                project
                    .decay_strength_weight
                    .unwrap_or(DEFAULT_STRENGTH_WEIGHT),
            )
        });
        let strength_floor = project
            .decay_strength_floor
            .unwrap_or(DEFAULT_STRENGTH_FLOOR);

        let mut results = Vec::with_capacity(vector_results.len());
        for vr in vector_results {
            let mut memory = match self.get_without_tracking(project_id, &vr.id).await? {
                Some(m) => m,
                None => continue,
            };

            // Indexer skip markers are change-detection bookkeeping, not
            // content; their stray vectors (issue #37) must not surface as
            // search hits.
            if memory.is_index_skip_marker() {
                continue;
            }

            // Resolve content (fold/ for local agent memories, SQLite for everything else)
            self.resolve_memory_content(&mut memory, &project, &project_root)
                .await;

            // Calculate decay-adjusted strength
            let strength = calculate_strength(
                memory.updated_at,
                memory.last_accessed,
                memory.retrieval_count,
                half_life,
                strength_floor,
            );

            // Blend semantic relevance with retrieval strength
            let combined_score = blend_scores(vr.score as f64, strength, strength_weight);

            results.push(MemorySearchResult::with_decay(
                memory,
                vr.score,
                strength as f32,
                combined_score as f32,
            ));
        }

        // Re-rank by combined score (decay-weighted)
        results.sort_by(|a, b| {
            b.combined_score
                .partial_cmp(&a.combined_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Drop file rows the current rules would refuse to index (see
        // StoredFileRules) before the limit, so they cannot take a slot.
        if results
            .iter()
            .any(|r| r.memory.source.as_deref() == Some("file"))
        {
            let rules = self.stored_file_rules(project_id).await?;
            rules
                .retain(&mut results, |r| {
                    (r.memory.source.as_deref(), r.memory.file_path.as_deref())
                })
                .await;
        }

        // Truncate to requested limit
        results.truncate(limit);

        // Update access tracking in the background so search never stalls on a write lock.
        self.track_search_access(&results);

        Ok(results)
    }

    /// The rules a stored file row of `project_id` must still meet to be
    /// returned by a read.
    async fn stored_file_rules(
        &self,
        project_id: &str,
    ) -> Result<crate::services::StoredFileRules> {
        let project = crate::db::get_project(&self.db, project_id).await?;
        Ok(crate::services::StoredFileRules::for_project(&project))
    }

    /// Delete every file row the current rules refuse for safety (see
    /// StoredFileRules and StoredPathVerdict::Refused), across all
    /// projects. Run once at startup after an upgrade: rows stored before a
    /// rule existed (a `.env` read through a link, a file under a
    /// `.foldignore`, every row of a project rooted in `/proc`) are
    /// otherwise only pruned by the next full pass of their project, and a
    /// system-rooted project never completes one. Rows whose only fault is
    /// their path's form are left alone; reads leave them out. Returns the
    /// number of paths pruned.
    pub async fn prune_refused_file_rows(&self) -> Result<u64> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT project_id, file_path FROM memories \
             WHERE source = 'file' AND file_path IS NOT NULL ORDER BY project_id",
        )
        .fetch_all(&self.db)
        .await?;

        let mut by_project: HashMap<String, Vec<String>> = HashMap::new();
        for (project_id, file_path) in rows {
            by_project.entry(project_id).or_default().push(file_path);
        }

        let mut pruned = 0u64;
        for (project_id, paths) in by_project {
            let project = match crate::db::get_project(&self.db, &project_id).await {
                Ok(project) => project,
                Err(e) => {
                    warn!(project_id = %project_id, error = %e, "Prune skipped a project it could not load");
                    continue;
                }
            };
            let rules = crate::services::StoredFileRules::for_project(&project);
            for path in paths {
                if rules.verdict(&path).await != crate::services::StoredPathVerdict::Refused {
                    continue;
                }
                self.delete_by_file_path(&project.id, &project.slug, &path)
                    .await?;
                info!(project = %project.slug, file = %path, "Pruned rows the indexing rules now refuse");
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    /// Agentic search with link traversal - follows relationships for holographic retrieval.
    pub async fn search_agentic(
        &self,
        project_id: &str,
        project_slug: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<AgenticSearchResult>> {
        // Generate query embedding using search-priority providers
        let embedding = self
            .embeddings
            .embed_single_for_search_for_project(project_id, query)
            .await?;

        // Search Qdrant
        let qdrant_results = self
            .qdrant
            .search(project_slug, embedding, limit, None)
            .await?;

        let project = crate::db::get_project(&self.db, project_id).await?;
        let project_root = std::path::PathBuf::from(&project.root_path);

        let mut results = Vec::new();
        let mut seen_ids = HashSet::new();

        // Process direct matches
        for result in &qdrant_results {
            if seen_ids.contains(&result.id) {
                continue;
            }

            let mut memory = match self.get_without_tracking(project_id, &result.id).await? {
                Some(m) => m,
                None => continue,
            };

            // Never surface indexer skip markers (see search_inner).
            if memory.is_index_skip_marker() {
                continue;
            }

            self.resolve_memory_content(&mut memory, &project, &project_root)
                .await;
            let content = memory.content.clone().unwrap_or_default();

            seen_ids.insert(result.id.clone());
            results.push(AgenticSearchResult {
                memory: memory.clone(),
                content,
                score: result.score,
                is_neighbour: false,
            });

            // Follow links to include neighbours (holographic property)
            let linked_ids = self.get_linked_memory_ids(&result.id).await?;
            for link_id in linked_ids {
                if seen_ids.contains(&link_id) || results.len() >= limit * 2 {
                    continue;
                }

                if let Ok(Some(mut neighbour)) =
                    self.get_without_tracking(project_id, &link_id).await
                {
                    if neighbour.is_index_skip_marker() {
                        continue;
                    }
                    self.resolve_memory_content(&mut neighbour, &project, &project_root)
                        .await;
                    let neighbour_content = neighbour.content.clone().unwrap_or_default();
                    seen_ids.insert(link_id.clone());
                    results.push(AgenticSearchResult {
                        memory: neighbour,
                        content: neighbour_content,
                        score: result.score * 0.8, // Slightly lower score for neighbours
                        is_neighbour: true,
                    });
                }
            }
        }

        // Sort by score and limit
        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(limit);

        Ok(results)
    }

    /// Get linked memory IDs for a memory.
    async fn get_linked_memory_ids(&self, memory_id: &str) -> Result<Vec<String>> {
        let links: Vec<(String,)> = sqlx::query_as(
            r#"
            SELECT target_id FROM memory_links WHERE source_id = ?
            UNION
            SELECT source_id FROM memory_links WHERE target_id = ?
            "#,
        )
        .bind(memory_id)
        .bind(memory_id)
        .fetch_all(&self.db)
        .await?;

        Ok(links.into_iter().map(|(id,)| id).collect())
    }

    /// Schedule background access tracking for memories returned in search results.
    ///
    /// Runs outside the search response path so searches never wait on SQLite's
    /// write lock, and logs failures instead of surfacing them to callers.
    fn track_search_access(&self, results: &[MemorySearchResult]) {
        if results.is_empty() {
            return;
        }

        let ids: Vec<String> = results.iter().map(|r| r.memory.id.clone()).collect();
        let Some(slot) = self.embeddings.background_write_gate().try_reserve_queued() else {
            warn!(
                count = ids.len(),
                "Background write queue full; dropping search access tracking update"
            );
            return;
        };
        let db = self.db.clone();

        tokio::spawn(async move {
            let Some(_permit) = slot.acquire().await else {
                return;
            };

            for chunk in ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "UPDATE memories
                     SET retrieval_count = COALESCE(retrieval_count, 0) + 1,
                         last_accessed = datetime('now')
                     WHERE id IN ({placeholders})"
                );
                let mut query = sqlx::query(&sql);
                for id in chunk {
                    query = query.bind(id);
                }
                if let Err(error) = query.execute(&db).await {
                    warn!(
                        %error,
                        count = chunk.len(),
                        "Failed to update search access tracking"
                    );
                }
            }
        });
    }

    // =========================================================================
    // Context Reconstruction
    // =========================================================================

    /// Get holographic context around a memory.
    ///
    /// Performs BFS through links to reconstruct related context,
    /// and includes vector-similar memories not explicitly linked.
    pub async fn get_context(
        &self,
        project_id: &str,
        memory_id: &str,
        depth: usize,
    ) -> Result<ContextResponse> {
        let memory = self
            .get(project_id, memory_id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("Memory {}", memory_id)))?;

        let content = memory.content.clone().unwrap_or_default();

        let project = crate::db::get_project(&self.db, project_id).await?;
        let project_root = std::path::PathBuf::from(&project.root_path);

        let mut related = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(memory_id.to_string());

        // BFS through links
        let initial_links = self.get_linked_memory_ids(memory_id).await?;
        let mut queue: Vec<(String, usize)> = initial_links.into_iter().map(|id| (id, 1)).collect();

        while let Some((id, current_depth)) = queue.pop() {
            if visited.contains(&id) || current_depth > depth {
                continue;
            }
            visited.insert(id.clone());

            if let Ok(Some(mut related_memory)) = self.get_without_tracking(project_id, &id).await {
                self.resolve_memory_content(&mut related_memory, &project, &project_root)
                    .await;
                let related_content = related_memory.content.clone().unwrap_or_default();

                // Add links to queue for next depth
                if current_depth < depth {
                    let next_links = self.get_linked_memory_ids(&id).await?;
                    for link_id in next_links {
                        if !visited.contains(&link_id) {
                            queue.push((link_id, current_depth + 1));
                        }
                    }
                }

                related.push(MemoryWithContent {
                    memory: related_memory,
                    content: related_content,
                });
            }
        }

        // Also add vector-similar memories not explicitly linked
        let embedding = self
            .embeddings
            .embed_single_for_project(project_id, &content)
            .await?;
        let similar = self
            .qdrant
            .search(&project.slug, embedding, 5, None)
            .await?;

        for result in similar {
            if !visited.contains(&result.id) {
                if let Ok(Some(mut sim_memory)) =
                    self.get_without_tracking(project_id, &result.id).await
                {
                    self.resolve_memory_content(&mut sim_memory, &project, &project_root)
                        .await;
                    let sim_content = sim_memory.content.clone().unwrap_or_default();
                    related.push(MemoryWithContent {
                        memory: sim_memory,
                        content: sim_content,
                    });
                }
            }
        }

        Ok(ContextResponse {
            memory,
            content,
            related,
            depth,
        })
    }

    // =========================================================================
    // Legacy Compatibility Methods
    // =========================================================================

    /// Get context for a task (legacy compatibility).
    pub async fn get_context_for_task(
        &self,
        project_id: &str,
        project_slug: &str,
        task: &str,
        types: Option<Vec<MemoryType>>,
        limit: usize,
    ) -> Result<ContextResult> {
        let types = types.unwrap_or_else(|| {
            vec![
                MemoryType::Codebase,
                MemoryType::Spec,
                MemoryType::Decision,
                MemoryType::Session,
            ]
        });

        let per_type_limit = (limit / types.len()).max(1);

        let mut context = ContextResult {
            task: task.to_string(),
            code: Vec::new(),
            specs: Vec::new(),
            decisions: Vec::new(),
            sessions: Vec::new(),
            other: Vec::new(),
        };

        for memory_type in types {
            let results = self
                .search_with_type(
                    project_id,
                    project_slug,
                    task,
                    Some(memory_type),
                    per_type_limit,
                )
                .await?;

            for result in results {
                let item = ContextItem {
                    id: result.memory.id.clone(),
                    title: result.memory.title.clone(),
                    content: result
                        .memory
                        .content
                        .as_deref()
                        .unwrap_or("")
                        .chars()
                        .take(500)
                        .collect(),
                    score: result.score,
                    file_path: result.memory.file_path.clone(),
                    author: result.memory.author.clone(),
                };

                match memory_type {
                    MemoryType::Codebase => context.code.push(item),
                    MemoryType::Spec => context.specs.push(item),
                    MemoryType::Decision => context.decisions.push(item),
                    MemoryType::Session => context.sessions.push(item),
                    _ => context.other.push(item),
                }
            }
        }

        Ok(context)
    }

    /// Delete all memories for a project.
    pub async fn delete_all_for_project(
        &self,
        project_id: &str,
        project_slug: &str,
    ) -> Result<u64> {
        let result = sqlx::query(
            r#"
            DELETE FROM memories WHERE project_id = ?
            "#,
        )
        .bind(project_id)
        .execute(&self.db)
        .await?;

        // Delete collection from Qdrant
        self.qdrant.delete_collection(project_slug).await?;

        // Delete related links
        sqlx::query(
            r#"
            DELETE FROM memory_links WHERE project_id = ?
            "#,
        )
        .bind(project_id)
        .execute(&self.db)
        .await?;

        Ok(result.rows_affected())
    }

    /// Get memory count by type for a project.
    pub async fn count_by_type(&self, project_id: &str) -> Result<HashMap<String, i64>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            r#"
            SELECT type, COUNT(*) as count
            FROM memories
            WHERE project_id = ?
            GROUP BY type
            "#,
        )
        .bind(project_id)
        .fetch_all(&self.db)
        .await?;

        Ok(rows.into_iter().collect())
    }

    /// Insert or update memory in SQLite.
    /// Uses upsert to handle codebase files that may be re-indexed with the same path-based ID.
    async fn insert_memory(&self, memory: &Memory) -> Result<()> {
        insert_memory_row(&self.db, memory).await
    }

    /// Resolve content for a list of memories.
    pub async fn resolve_content_for_memories(
        &self,
        mut memories: Vec<Memory>,
        _project_slug: &str,
        _project_root_path: Option<&str>,
    ) -> Result<Vec<Memory>> {
        // Get project to find root path
        if let Some(first) = memories.first() {
            if let Ok(project) = crate::db::get_project(&self.db, &first.project_id).await {
                let project_root = std::path::PathBuf::from(&project.root_path);
                for memory in &mut memories {
                    self.resolve_memory_content(memory, &project, &project_root)
                        .await;
                }
            }
        }
        Ok(memories)
    }
}

/// Insert or update a memory without allowing an ID conflict to cross project ownership.
///
/// `language`, `line_start` and `line_end` are part of the update set
/// because a re-attempt of a previously failed file resolves by upserting
/// its real rows over the kept `index_failed` marker (issue #48): the
/// marker holds NULLs there, and the replacement must carry the real
/// values, not inherit the marker's.
pub(crate) async fn insert_memory_row(db: &DbPool, memory: &Memory) -> Result<()> {
    let result = sqlx::query(
        r#"
            INSERT INTO memories (
                id, project_id, slug, type, source, content, content_hash, content_storage,
                title, author, keywords, tags, context, file_path, language,
                line_start, line_end, status, assignee, metadata,
                created_at, updated_at, retrieval_count, last_accessed
            ) VALUES (
                ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
            )
            ON CONFLICT(id) DO UPDATE SET
                slug = excluded.slug,
                content = excluded.content,
                content_hash = excluded.content_hash,
                title = excluded.title,
                author = excluded.author,
                keywords = excluded.keywords,
                tags = excluded.tags,
                context = excluded.context,
                language = excluded.language,
                line_start = excluded.line_start,
                line_end = excluded.line_end,
                metadata = excluded.metadata,
                updated_at = excluded.updated_at
            WHERE memories.project_id = excluded.project_id
            "#,
    )
    .bind(&memory.id)
    .bind(&memory.project_id)
    .bind(&memory.slug)
    .bind(&memory.memory_type)
    .bind(&memory.source)
    .bind(&memory.content)
    .bind(&memory.content_hash)
    .bind(&memory.content_storage)
    .bind(&memory.title)
    .bind(&memory.author)
    .bind(&memory.keywords)
    .bind(&memory.tags)
    .bind(&memory.context)
    .bind(&memory.file_path)
    .bind(&memory.language)
    .bind(memory.line_start)
    .bind(memory.line_end)
    .bind(&memory.status)
    .bind(&memory.assignee)
    .bind(&memory.metadata)
    .bind(memory.created_at)
    .bind(memory.updated_at)
    .bind(memory.retrieval_count)
    .bind(memory.last_accessed)
    .execute(db)
    .await?;

    if result.rows_affected() == 0 {
        return Err(Error::Conflict(
            "Memory identifier is already in use".to_string(),
        ));
    }

    Ok(())
}

/// Context gathered for a task (legacy compatibility).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ContextResult {
    pub task: String,
    pub code: Vec<ContextItem>,
    pub specs: Vec<ContextItem>,
    pub decisions: Vec<ContextItem>,
    pub sessions: Vec<ContextItem>,
    pub other: Vec<ContextItem>,
}

/// A single context item (legacy compatibility).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ContextItem {
    pub id: String,
    pub title: Option<String>,
    pub content: String,
    pub score: f32,
    pub file_path: Option<String>,
    pub author: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT_A: &str = "project-a";
    const PROJECT_B: &str = "project-b";

    async fn setup_test_db() -> DbPool {
        let pool = db::init_pool(":memory:").await.unwrap();
        db::migrate(&pool).await.unwrap();

        for project_id in [PROJECT_A, PROJECT_B] {
            sqlx::query(
                r#"
                INSERT INTO projects (id, slug, name, provider, root_path)
                VALUES (?, ?, ?, 'local', ?)
                "#,
            )
            .bind(project_id)
            .bind(project_id)
            .bind(project_id)
            .bind(format!("/tmp/{project_id}"))
            .execute(&pool)
            .await
            .unwrap();
        }

        pool
    }

    fn test_memory(id: &str, project_id: &str, slug: &str, content: &str) -> Memory {
        let now = Utc::now();
        Memory {
            id: id.to_string(),
            project_id: project_id.to_string(),
            slug: Some(slug.to_string()),
            memory_type: "general".to_string(),
            source: Some("agent".to_string()),
            content: Some(content.to_string()),
            content_hash: None,
            content_storage: None,
            title: Some(content.to_string()),
            author: None,
            keywords: None,
            tags: None,
            context: None,
            file_path: None,
            language: None,
            line_start: None,
            line_end: None,
            status: None,
            assignee: None,
            metadata: None,
            created_at: now,
            updated_at: now,
            retrieval_count: 0,
            last_accessed: None,
        }
    }

    #[tokio::test]
    async fn slug_resolution_reuses_same_project_legacy_id() {
        let db = setup_test_db().await;
        let slug = "shared-slug";
        let legacy_id = fold_storage::slug_to_id(slug);
        insert_memory_row(
            &db,
            &test_memory(&legacy_id, PROJECT_A, slug, "legacy content"),
        )
        .await
        .unwrap();

        let resolved = resolve_slug_memory_id(&db, PROJECT_A, slug).await.unwrap();

        assert_eq!(resolved, legacy_id);
    }

    #[tokio::test]
    async fn equal_slugs_in_different_projects_do_not_collide() {
        let db = setup_test_db().await;
        let slug = "shared-slug";
        let legacy_id = fold_storage::slug_to_id(slug);
        insert_memory_row(
            &db,
            &test_memory(&legacy_id, PROJECT_B, slug, "project B content"),
        )
        .await
        .unwrap();

        let project_a_id = resolve_slug_memory_id(&db, PROJECT_A, slug).await.unwrap();
        assert_ne!(project_a_id, legacy_id);
        assert_eq!(project_a_id, project_scoped_slug_id(PROJECT_A, slug));

        insert_memory_row(
            &db,
            &test_memory(&project_a_id, PROJECT_A, slug, "project A content"),
        )
        .await
        .unwrap();

        let project_b_row: (String, Option<String>) =
            sqlx::query_as("SELECT project_id, content FROM memories WHERE id = ?")
                .bind(&legacy_id)
                .fetch_one(&db)
                .await
                .unwrap();
        let project_a_row: (String, Option<String>) =
            sqlx::query_as("SELECT project_id, content FROM memories WHERE id = ?")
                .bind(&project_a_id)
                .fetch_one(&db)
                .await
                .unwrap();

        assert_eq!(
            project_b_row,
            (PROJECT_B.to_string(), Some("project B content".to_string()))
        );
        assert_eq!(
            project_a_row,
            (PROJECT_A.to_string(), Some("project A content".to_string()))
        );
    }

    #[tokio::test]
    async fn upsert_rejects_id_owned_by_another_project() {
        let db = setup_test_db().await;
        let id = "existing-memory-id";
        insert_memory_row(
            &db,
            &test_memory(id, PROJECT_B, "project-b-slug", "project B content"),
        )
        .await
        .unwrap();

        let error = insert_memory_row(
            &db,
            &test_memory(id, PROJECT_A, "project-a-slug", "project A content"),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, Error::Conflict(_)));

        let row: (String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT project_id, slug, content FROM memories WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            row,
            (
                PROJECT_B.to_string(),
                Some("project-b-slug".to_string()),
                Some("project B content".to_string()),
            )
        );
    }
}

#[cfg(test)]
pub(crate) mod heal_tests {
    use super::*;

    fn memory_row(content: &str, metadata: serde_json::Value, start: i32, end: i32) -> Memory {
        let now = Utc::now();
        Memory {
            id: "m1".into(),
            project_id: "p1".into(),
            slug: None,
            memory_type: "codebase".into(),
            source: Some("file".into()),
            content: Some(content.into()),
            content_hash: None,
            content_storage: None,
            title: Some("t".into()),
            author: None,
            keywords: None,
            tags: None,
            context: None,
            file_path: Some("src/a.rs".into()),
            language: None,
            line_start: Some(start),
            line_end: Some(end),
            status: None,
            assignee: None,
            metadata: Some(metadata.to_string()),
            created_at: now,
            updated_at: now,
            retrieval_count: 0,
            last_accessed: None,
        }
    }

    /// A one-line export, the shape that made the heal send megabytes per
    /// call: every chunk the chunker cuts from it points at line 1.
    fn long_line(bytes: usize) -> String {
        let mut out = String::with_capacity(bytes + 32);
        let mut i = 0u64;
        while out.len() < bytes {
            out.push_str(&format!("<td class=\"c{}\">{:08}</td>", i % 7, i));
            i += 1;
        }
        out.truncate(bytes);
        out
    }

    /// A source snapshot cut exactly as the heal cuts it for rows indexed in
    /// format 1, whose chunks are no longer made but still have to heal.
    fn file(text: &str, rel_path: &str) -> SourceFile {
        let hash = {
            let mut hasher = Sha256::new();
            hasher.update(text.as_bytes());
            hex::encode(hasher.finalize())
        };
        let chunks = ChunkerService::with_config(configured_chunker_config())
            .chunk(text, &IndexerService::detect_language(rel_path));
        SourceFile {
            hash,
            text: text.to_string(),
            chunks: Some(chunks),
            in_sections: false,
        }
    }

    /// The row the indexer writes for chunk `index` of `f`.
    fn chunk_row(f: &SourceFile, rel_path: &str, index: usize, content: &str) -> Memory {
        let chunks = f.chunks.as_ref().unwrap();
        let chunk = &chunks[index];
        let mut m = memory_row(
            content,
            json!({"chunk_index": index, "content_hash": f.hash}),
            chunk.start_line as i32,
            chunk.end_line as i32,
        );
        m.file_path = Some(rel_path.into());
        m.context = Some(format!(
            "Chunk {} of {}: {}",
            index + 1,
            chunks.len(),
            rel_path
        ));
        m
    }

    #[test]
    fn each_long_line_chunk_row_embeds_its_own_piece_within_the_budget() {
        let text = long_line(40_000);
        let f = file(&text, "export.html");
        let chunks = f.chunks.as_ref().unwrap();
        assert!(chunks.len() >= 3, "the line is cut into pieces");
        assert!(chunks.iter().all(|c| c.start_line == 1 && c.end_line == 1));

        let mut seen = HashSet::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let summary = format!("Summary for section {}.", i + 1);
            let m = chunk_row(&f, "export.html", i, &summary);
            let got = rebuild_file_embed_source(&m, Some(&f)).expect("matched");
            let (expected, _) =
                bounded_embedding_text(&chunk.content, &summary, EMBED_INPUT_BYTE_BUDGET);
            assert_eq!(got, expected, "chunk {i} is the indexer's input");
            assert!(got.len() <= EMBED_INPUT_BYTE_BUDGET);
            assert!(seen.insert(got), "chunk {i} has an input of its own");
        }
    }

    #[test]
    fn a_chunk_row_that_stored_its_own_text_embeds_it_alone() {
        // With no summary the indexer stores the chunk itself as content
        // and embeds the chunk alone, bounded.
        let f = file(&long_line(40_000), "export.html");
        let chunk = f.chunks.as_ref().unwrap()[1].clone();
        let m = chunk_row(&f, "export.html", 1, &chunk.content);
        assert_eq!(
            rebuild_file_embed_source(&m, Some(&f)),
            Some(bounded_embedding_text(&chunk.content, "", EMBED_INPUT_BYTE_BUDGET).0)
        );
    }

    #[test]
    fn a_chunk_row_that_does_not_match_its_recut_chunk_is_deferred() {
        let f = file(&long_line(40_000), "export.html");
        let total = f.chunks.as_ref().unwrap().len();
        let good = chunk_row(&f, "export.html", 0, "summary");
        assert!(rebuild_file_embed_source(&good, Some(&f)).is_some());

        // The file changed since it was indexed, or cannot be read.
        let mut stale = good.clone();
        stale.metadata = Some(json!({"chunk_index": 0, "content_hash": "stale"}).to_string());
        assert!(rebuild_file_embed_source(&stale, Some(&f)).is_none());
        assert!(rebuild_file_embed_source(&good, None).is_none());

        // The file was never cut.
        let uncut = SourceFile {
            hash: f.hash.clone(),
            text: f.text.clone(),
            chunks: None,
            in_sections: false,
        };
        assert!(rebuild_file_embed_source(&good, Some(&uncut)).is_none());

        // No chunk at that index.
        let mut beyond = good.clone();
        beyond.metadata = Some(json!({"chunk_index": total, "content_hash": f.hash}).to_string());
        assert!(rebuild_file_embed_source(&beyond, Some(&f)).is_none());

        // A different line range.
        let mut moved = good.clone();
        moved.line_end = Some(2);
        assert!(rebuild_file_embed_source(&moved, Some(&f)).is_none());

        // A different chunk count than the indexer recorded.
        let mut recount = good.clone();
        recount.context = Some(format!("Chunk 1 of {}: export.html", total + 1));
        assert!(rebuild_file_embed_source(&recount, Some(&f)).is_none());
    }

    #[test]
    fn summary_and_raw_rows_embed_stored_content_through_the_bound() {
        let sentinel = memory_row("File summary.", json!({"is_file_summary": true}), 0, 0);
        assert_eq!(
            rebuild_file_embed_source(&sentinel, None).as_deref(),
            Some("File summary.")
        );
        let raw = memory_row("raw note", json!({"raw_content": true}), 0, 0);
        assert_eq!(
            rebuild_file_embed_source(&raw, None).as_deref(),
            Some("raw note")
        );
        let big = long_line(40_000);
        let big_raw = memory_row(&big, json!({"raw_content": true}), 0, 0);
        let got = rebuild_file_embed_source(&big_raw, None).unwrap();
        assert_eq!(
            got,
            bounded_embedding_text(&big, "", EMBED_INPUT_BYTE_BUDGET).0
        );
        assert!(got.len() <= EMBED_INPUT_BYTE_BUDGET);
        let empty = memory_row("   ", json!({"is_file_summary": true}), 0, 0);
        assert!(rebuild_file_embed_source(&empty, None).is_none());
    }

    // ── A heal sends what the indexer sent, and stops between rows ──

    /// What the recording embeddings stub does on its next call, once.
    pub(crate) enum StopOnNextEmbed {
        CancelJob(String),
        PauseProject(String),
    }

    pub(crate) type SharedInputs = Arc<std::sync::Mutex<Vec<String>>>;
    pub(crate) type SharedStop = Arc<std::sync::Mutex<Option<StopOnNextEmbed>>>;

    /// An embeddings endpoint that records every input it is sent and can
    /// cancel a job or pause a project from inside one call, the way an
    /// operator's request lands while a heal is waiting on the provider.
    pub(crate) struct RecordingEmbeddings {
        pub(crate) service: Arc<EmbeddingService>,
        pub(crate) inputs: SharedInputs,
        pub(crate) stop: SharedStop,
        pub(crate) server: tokio::task::JoinHandle<()>,
    }

    impl RecordingEmbeddings {
        pub(crate) fn take_inputs(&self) -> Vec<String> {
            std::mem::take(&mut *self.inputs.lock().unwrap())
        }

        pub(crate) fn stop_on_next_embed(&self, stop: StopOnNextEmbed) {
            *self.stop.lock().unwrap() = Some(stop);
        }
    }

    pub(crate) async fn recording_embeddings(db: DbPool) -> RecordingEmbeddings {
        use axum::{extract::State, routing::post, Json, Router};

        let inputs: SharedInputs = Arc::default();
        let stop: SharedStop = Arc::default();
        let app = Router::new()
            .route(
                "/embeddings",
                post(
                    |State((inputs, stop, db)): State<(SharedInputs, SharedStop, DbPool)>,
                     Json(body): Json<Value>| async move {
                        let input = body["input"].as_str().unwrap_or_default().to_string();
                        inputs.lock().unwrap().push(input);
                        let action = stop.lock().unwrap().take();
                        match action {
                            Some(StopOnNextEmbed::CancelJob(job_id)) => {
                                db::cancel_job(&db, &job_id).await.unwrap();
                            }
                            Some(StopOnNextEmbed::PauseProject(project_id)) => {
                                db::set_project_pause(&db, &project_id, None, None)
                                    .await
                                    .unwrap();
                            }
                            None => {}
                        }
                        Json(json!({"data": [{"embedding": vec![0.1_f32; 768], "index": 0}]}))
                    },
                ),
            )
            .with_state((inputs.clone(), stop.clone(), db.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let service = Arc::new(
            EmbeddingService::from_config(&crate::config::EmbeddingConfig {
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
            .unwrap()
            .with_usage_db(db),
        );
        RecordingEmbeddings {
            service,
            inputs,
            stop,
            server,
        }
    }

    /// An LLM that summarises every section it is asked about, in the
    /// combined sections-and-file reply the indexer asks for.
    pub(crate) async fn summarising_llm() -> (Arc<LlmService>, tokio::task::JoinHandle<()>) {
        use axum::{routing::post, Json, Router};

        let app = Router::new().route(
            "/chat/completions",
            post(|Json(body): Json<Value>| async move {
                let prompt = body["messages"][0]["content"].as_str().unwrap_or("");
                let n = prompt.matches("### Section ").count();
                let content = if n > 0 && prompt.contains("\"sections\"") {
                    let sections: Vec<Value> = (1..=n)
                        .map(|id| {
                            json!({
                                "id": id,
                                "title": format!("Section {id}"),
                                "summary": format!("Summary for section {id}.")
                            })
                        })
                        .collect();
                    json!({
                        "sections": sections,
                        "file": {
                            "title": "Export",
                            "summary": "A one-line table export.",
                            "keywords": ["export", "table"],
                            "tags": ["html"],
                            "created_date": null
                        }
                    })
                    .to_string()
                } else {
                    json!({"links": []}).to_string()
                };
                Json(json!({"choices": [{"message": {"content": content}}]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let llm = Arc::new(LlmService::from_config(&crate::config::LlmConfig {
            providers: vec![crate::config::LlmProvider {
                name: "test".to_string(),
                provider_type: Some("openai_compat".to_string()),
                base_url: format!("http://{address}"),
                model: "test".to_string(),
                api_key: "unused".to_string(),
                priority: 1,
                extra_headers: None,
            }],
        }));
        (llm, server)
    }

    /// A project holding one long-line export (several chunk rows on line
    /// 1, plus the file summary) and one small multi-line file, indexed by
    /// the real indexer into an in-process vector store.
    pub(crate) struct IndexedProject {
        pub(crate) db: DbPool,
        pub(crate) embeddings: RecordingEmbeddings,
        pub(crate) llm: Arc<LlmService>,
        pub(crate) memory: MemoryService,
        pub(crate) qdrant: Arc<QdrantService>,
        pub(crate) project_id: String,
        /// Every input the indexer sent while indexing.
        pub(crate) indexed_inputs: Vec<String>,
        pub(crate) servers: Vec<tokio::task::JoinHandle<()>>,
        _root: tempfile::TempDir,
    }

    pub(crate) const PARITY_PROJECT: &str = "heal-parity";

    pub(crate) async fn indexed_project() -> IndexedProject {
        let pool = db::init_pool(":memory:").await.unwrap();
        db::migrate(&pool).await.unwrap();
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("export.html"), long_line(40_000)).unwrap();
        let notes: String = (1..=40)
            .map(|i| format!("Note line {i}: the heal re-cuts files the indexer's way.\n"))
            .collect();
        std::fs::write(root.path().join("notes.txt"), notes).unwrap();
        let root_str = root.path().to_string_lossy().to_string();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path)
             VALUES (?, ?, ?, 'local', ?)",
        )
        .bind(PARITY_PROJECT)
        .bind(PARITY_PROJECT)
        .bind(PARITY_PROJECT)
        .bind(&root_str)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO jobs (id, type, status, project_id)
             VALUES ('index-job', 'index_project', 'running', ?)",
        )
        .bind(PARITY_PROJECT)
        .execute(&pool)
        .await
        .unwrap();

        let embeddings = recording_embeddings(pool.clone()).await;
        let (llm, llm_server) = summarising_llm().await;
        let qdrant = Arc::new(
            QdrantService::new_stub_store(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "parity_",
            ))
            .unwrap(),
        );
        let memory = MemoryService::new(
            pool.clone(),
            qdrant.clone(),
            embeddings.service.clone(),
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        let indexer = IndexerService::new(memory.clone(), llm.clone());
        let mut project = crate::models::Project::new(PARITY_PROJECT.to_string());
        project.id = PARITY_PROJECT.to_string();
        project.slug = PARITY_PROJECT.to_string();
        project.root_path = Some(root_str);
        for name in ["export.html", "notes.txt"] {
            let indexed = indexer
                .index_file(
                    &root.path().join(name),
                    &project,
                    root.path(),
                    None,
                    false,
                    "index-job",
                    None,
                )
                .await
                .unwrap();
            assert!(indexed, "{name} was indexed");
        }
        let indexed_inputs = embeddings.take_inputs();
        IndexedProject {
            db: pool,
            embeddings,
            llm,
            memory,
            qdrant,
            project_id: PARITY_PROJECT.to_string(),
            indexed_inputs,
            servers: vec![llm_server],
            _root: root,
        }
    }

    impl IndexedProject {
        /// Drop every vector, as a provider switch or a restore without the
        /// vector store leaves it.
        pub(crate) async fn lose_vectors(&self) {
            self.qdrant.delete_collection(PARITY_PROJECT).await.unwrap();
        }

        /// A heal job row in the state a worker runs it in.
        async fn running_heal_job(&self, job_id: &str) {
            sqlx::query(
                "INSERT INTO jobs (id, type, status, project_id)
                 VALUES (?, 'heal_embeddings', 'running', ?)",
            )
            .bind(job_id)
            .bind(PARITY_PROJECT)
            .execute(&self.db)
            .await
            .unwrap();
        }

        fn guard(&self) -> IndexGuard {
            IndexGuard::new(self.llm.clone(), self.embeddings.service.clone())
        }

        async fn heal(&self, job_id: &str) -> HealProjectReport {
            self.memory
                .heal_project_embeddings(
                    &self.guard(),
                    WorkOrigin::OperatorRequest,
                    PARITY_PROJECT,
                    job_id,
                    |_, _| {},
                )
                .await
                .unwrap()
        }

        pub(crate) fn stop(self) {
            self.embeddings.server.abort();
            for server in self.servers {
                server.abort();
            }
        }
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    /// The rule a provider switch depends on: a healed row gets exactly
    /// the input a fresh index of its file gave it, byte for byte, and on
    /// a long-line file that input is bounded, not the whole line.
    #[tokio::test]
    async fn a_long_line_file_heals_byte_identical_to_the_indexer_within_the_budget() {
        let p = indexed_project().await;
        let rows = p.memory.list_non_marker_rows(PARITY_PROJECT).await.unwrap();
        assert!(
            rows.len() >= 5,
            "export.html gives several chunks and a file summary: {rows:?}"
        );
        assert_eq!(p.indexed_inputs.len(), rows.len(), "one input per row");

        p.lose_vectors().await;
        p.running_heal_job("heal-job").await;
        let report = p.heal("heal-job").await;
        let healed = p.embeddings.take_inputs();

        assert_eq!(report.rows_missing, rows.len() as u64);
        assert_eq!(report.reembedded, rows.len() as u64, "{report:?}");
        assert_eq!(report.deferred, 0, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(!report.interrupted);
        assert_eq!(
            sorted(healed.clone()),
            sorted(p.indexed_inputs.clone()),
            "every heal input is byte-identical to the indexer's"
        );
        // The bound applies before the metadata lines build_embedding_text
        // appends (context and title for a chunk), so an input may pass the
        // budget by those lines and nothing more. Before this change one
        // input here was the whole 40,000-byte line plus its summary.
        for input in &healed {
            assert!(
                input.len() <= EMBED_INPUT_BYTE_BUDGET + 200,
                "{} bytes sent",
                input.len()
            );
        }

        p.stop();
    }

    /// A commit row is embedded from its message at index time; the heal
    /// sends the same text, not the stored content (header and file list).
    #[tokio::test]
    async fn a_commit_row_heals_from_its_message_like_the_indexer() {
        let p = indexed_project().await;
        let message = "Keep memories under a lowered cap\n\nThe body explains why.";
        let content = format!(
            "Commit: abc1234def\nAuthor: A <a@example.com>\nDate: 2026-12-20\n\n{message}\n\nFiles changed (1):\n- src/a.rs (modified)\n"
        );
        let memory_id = crate::models::new_id();
        p.memory
            .add_for_indexing_job(
                PARITY_PROJECT,
                PARITY_PROJECT,
                "index-job",
                MemoryCreate {
                    id: Some(memory_id.clone()),
                    memory_type: MemoryType::Commit,
                    content: content.clone(),
                    embedding_content: Some(message.to_string()),
                    source: Some(MemorySource::Git),
                    title: Some("[abc1234] Keep memories under a lowered cap".to_string()),
                    tags: vec!["commit".to_string()],
                    metadata: HashMap::from([
                        ("sha".to_string(), json!("abc1234def")),
                        ("content_hash".to_string(), json!("abc1234def")),
                    ]),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let indexed = p.embeddings.take_inputs();
        assert_eq!(indexed.len(), 1);
        let commit = db::create_git_commit(
            &p.db,
            db::CreateGitCommit {
                id: crate::models::new_id(),
                project_id: PARITY_PROJECT.to_string(),
                sha: "abc1234def".to_string(),
                message: message.to_string(),
                author_name: Some("A".to_string()),
                author_email: Some("a@example.com".to_string()),
                files_changed: None,
                insertions: None,
                deletions: None,
                committed_at: "2026-12-20T00:00:00Z".to_string(),
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE git_commits SET summary_memory_id = ? WHERE id = ?")
            .bind(&memory_id)
            .bind(&commit.id)
            .execute(&p.db)
            .await
            .unwrap();

        p.lose_vectors().await;
        p.running_heal_job("heal-job").await;
        let report = p.heal("heal-job").await;
        let healed = p.embeddings.take_inputs();
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(healed.contains(&indexed[0]), "the indexer's commit input");
        assert!(
            !healed.iter().any(|input| input.starts_with("Commit: ")),
            "the stored content is not embedded"
        );
        p.stop();
    }

    #[tokio::test]
    async fn a_commit_row_with_whitespace_message_falls_back_to_stored_content() {
        let p = indexed_project().await;
        let content = "Commit: def5678abc\nAuthor: A <a@example.com>\nDate: 2026-12-20\n\nFallback body\n";
        let memory_id = crate::models::new_id();
        p.memory
            .add_for_indexing_job(
                PARITY_PROJECT,
                PARITY_PROJECT,
                "index-job",
                MemoryCreate {
                    id: Some(memory_id.clone()),
                    memory_type: MemoryType::Commit,
                    content: content.to_string(),
                    source: Some(MemorySource::Git),
                    title: Some("[def5678] Fallback".to_string()),
                    tags: vec!["commit".to_string()],
                    metadata: HashMap::from([
                        ("sha".to_string(), json!("def5678abc")),
                        ("content_hash".to_string(), json!("def5678abc")),
                    ]),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let _ = p.embeddings.take_inputs();
        let commit = db::create_git_commit(
            &p.db,
            db::CreateGitCommit {
                id: crate::models::new_id(),
                project_id: PARITY_PROJECT.to_string(),
                sha: "def5678abc".to_string(),
                message: "   \n\t ".to_string(),
                author_name: Some("A".to_string()),
                author_email: Some("a@example.com".to_string()),
                files_changed: None,
                insertions: None,
                deletions: None,
                committed_at: "2026-12-20T00:00:00Z".to_string(),
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE git_commits SET summary_memory_id = ? WHERE id = ?")
            .bind(&memory_id)
            .bind(&commit.id)
            .execute(&p.db)
            .await
            .unwrap();

        p.lose_vectors().await;
        p.running_heal_job("heal-job").await;
        let report = p.heal("heal-job").await;
        let healed = p.embeddings.take_inputs();
        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(report.reembedded, report.rows_missing, "{report:?}");
        assert!(
            healed.iter().any(|input| input.starts_with("Commit: def5678abc")),
            "empty/whitespace commit message should fall back to stored content: {healed:?}"
        );
        p.stop();
    }

    fn row_with(title: Option<&str>, keywords: &[&str]) -> Memory {
        let mut m = memory_row("unused", json!({}), 0, 0);
        m.title = title.map(str::to_string);
        m.context = Some("Source file: src/a.rs (3 chunks, 900 bytes)".to_string());
        m.keywords = Some(serde_json::to_string(keywords).unwrap());
        m.tags = Some(serde_json::to_string(&["rust"]).unwrap());
        m
    }

    #[test]
    fn an_ordinary_embedding_input_is_unchanged_by_the_bounds() {
        let m = row_with(Some("A title"), &["cap", "heal"]);
        assert_eq!(
            embedding_input(&m, "Summary text."),
            "Summary text.\nSource file: src/a.rs (3 chunks, 900 bytes)\ncap heal\nrust\nA title"
        );
    }

    #[test]
    fn the_text_part_is_bounded_on_every_path() {
        // A file summary, agent or PR row over the budget: before, only
        // chunk and raw rows were bounded on add.
        let long = long_line(40_000);
        let m = row_with(None, &[]);
        let input = embedding_input(&m, &long);
        let (bounded, _) = bounded_embedding_text(&long, "", EMBED_INPUT_BYTE_BUDGET);
        assert_eq!(
            input,
            format!("{bounded}\nSource file: src/a.rs (3 chunks, 900 bytes)\nrust")
        );
    }

    #[test]
    fn the_joined_input_is_bounded() {
        // A title echoing a chunk, the shape that carried one input to
        // 21,669 bytes.
        let long = long_line(40_000);
        let m = row_with(Some(long.as_str()), &["k"; 2_000]);
        let input = embedding_input(&m, &long);
        assert_eq!(input.len(), EMBED_JOINED_BYTE_BUDGET);
        let (bounded, _) = bounded_embedding_text(&long, "", EMBED_INPUT_BYTE_BUDGET);
        assert!(input.starts_with(&format!("{bounded}\nSource file: ")));

        // Cut on a character boundary.
        let wide = "é".repeat(EMBED_JOINED_BYTE_BUDGET);
        let m = row_with(Some(wide.as_str()), &[]);
        let input = embedding_input(&m, "short");
        assert!(input.len() <= EMBED_JOINED_BYTE_BUDGET);
        assert!(input.len() >= EMBED_JOINED_BYTE_BUDGET - 1);
    }

    #[tokio::test]
    async fn a_changed_files_rows_do_not_cut_it_and_the_text_is_dropped_after_cutting() {
        let text = long_line(40_000);
        let mut f = file(&text, "export.html");
        f.chunks = None;
        f.ensure_chunks("export.html", Some("another hash"), None)
            .await;
        assert!(f.chunks.is_none(), "no cut for a row of a changed file");
        assert_eq!(f.text, text);

        let hash = f.hash.clone();
        f.ensure_chunks("export.html", Some(&hash), None).await;
        assert!(f.chunks.as_ref().is_some_and(|c| c.len() >= 3));
        assert!(
            f.text.is_empty(),
            "the raw text is not kept beside the chunks"
        );
    }

    /// An upgrade leaves indexed files as they are, so a heal after it (a
    /// change of embedding provider, say) has to give the rows of every
    /// format the text they were indexed with.
    #[tokio::test]
    async fn rows_of_every_format_heal_with_the_text_they_were_indexed_with() {
        use crate::services::INDEX_FORMAT_VERSION;
        const PATH: &str = "guide.md";
        let text: String = (0..8)
            .map(|i| format!("## Topic {i}\n\n{}\n", "What it says.\n".repeat(90)))
            .collect();
        let old = file(&text, PATH);
        let chunker = ChunkerService::with_config(configured_chunker_config());
        let sections = SourceFile {
            hash: old.hash.clone(),
            text: text.clone(),
            chunks: Some(chunker.sections(&text, "markdown")),
            in_sections: true,
        };
        assert_ne!(
            old.chunks.as_ref().unwrap().len(),
            sections.chunks.as_ref().unwrap().len(),
            "the two formats cut this file differently"
        );

        for (version, indexed) in [
            (None, &old),
            (Some(1), &old),
            (Some(INDEX_FORMAT_VERSION), &sections),
        ] {
            let mut snapshot = SourceFile {
                hash: old.hash.clone(),
                text: text.clone(),
                chunks: None,
                in_sections: false,
            };
            snapshot.ensure_chunks(PATH, Some(&old.hash), version).await;
            for (i, chunk) in indexed.chunks.as_ref().unwrap().iter().enumerate() {
                let mut row = chunk_row(indexed, PATH, i, "Its summary.");
                let mut metadata = row.metadata_map();
                if let Some(version) = version {
                    metadata.insert("index_version".to_string(), json!(version));
                }
                row.metadata = Some(serde_json::to_string(&metadata).unwrap());
                let (expected, _) = bounded_embedding_text(
                    &chunk.content,
                    "Its summary.",
                    EMBED_INPUT_BYTE_BUDGET,
                );
                assert_eq!(
                    rebuild_file_embed_source(&row, Some(&snapshot)),
                    Some(expected),
                    "format {version:?}, chunk {i}"
                );
                let other = if version == Some(INDEX_FORMAT_VERSION) {
                    &old
                } else {
                    &sections
                };
                assert!(
                    rebuild_file_embed_source(&row, Some(other)).is_none(),
                    "a cut of another format never stands in"
                );
            }
        }
    }

    /// A cancel that lands while the heal waits on the provider stops it
    /// before the next row: one call, not the rest of the project.
    #[tokio::test]
    async fn a_cancel_mid_heal_stops_within_one_row() {
        let p = indexed_project().await;
        let rows = p.memory.list_non_marker_rows(PARITY_PROJECT).await.unwrap();
        p.lose_vectors().await;
        p.running_heal_job("heal-job").await;

        p.embeddings
            .stop_on_next_embed(StopOnNextEmbed::CancelJob("heal-job".to_string()));
        let report = p.heal("heal-job").await;

        assert_eq!(p.embeddings.take_inputs().len(), 1, "one call, then stop");
        assert!(report.interrupted);
        assert_eq!(report.reembedded, 1);
        assert!(rows.len() > 1);
        p.stop();
    }

    /// A project pause stops the heal between rows the same way.
    #[tokio::test]
    async fn a_paused_projects_heal_stops_within_one_row() {
        let p = indexed_project().await;
        p.lose_vectors().await;
        p.running_heal_job("heal-job").await;

        p.embeddings
            .stop_on_next_embed(StopOnNextEmbed::PauseProject(PARITY_PROJECT.to_string()));
        let report = p.heal("heal-job").await;

        assert_eq!(p.embeddings.take_inputs().len(), 1, "one call, then stop");
        assert!(report.interrupted);
        assert_eq!(report.reembedded, 1);

        // A project already paused when the heal starts sends nothing.
        let second = p.heal("heal-job").await;
        assert!(second.interrupted);
        assert!(p.embeddings.take_inputs().is_empty());
        p.stop();
    }

    // ── The heal asks before it spends (issue #54) ──────────────────

    /// A counting embeddings endpoint that answers every request with a
    /// 500, plus the service pointed at it.
    async fn failing_embeddings() -> (
        Arc<EmbeddingService>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::{http::StatusCode, routing::post, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/embeddings",
                post(|axum::extract::State(hits): axum::extract::State<Arc<AtomicUsize>>| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": {"message": "upstream is down"}})),
                    )
                }),
            )
            .with_state(hits.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let embeddings = Arc::new(
            EmbeddingService::from_config(&crate::config::EmbeddingConfig {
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
        (embeddings, hits, server)
    }

    fn heal_service(db: DbPool, embeddings: Arc<EmbeddingService>) -> (MemoryService, IndexGuard) {
        let qdrant = Arc::new(
            QdrantService::new_unchecked(&fold_qdrant::QdrantConfig::new(
                "http://127.0.0.1:1",
                "test54_",
            ))
            .unwrap(),
        );
        let llm = Arc::new(LlmService::from_config(&crate::config::LlmConfig {
            providers: vec![],
        }));
        let service = MemoryService::new(
            db,
            qdrant,
            embeddings.clone(),
            llm.clone(),
            Arc::new(FoldStorageService::new()),
        );
        (service, IndexGuard::new(llm, embeddings))
    }

    fn rows(n: usize) -> Vec<(String, Option<String>, Option<String>)> {
        (0..n)
            .map(|i| (format!("row-{i}"), None, Some("agent".to_string())))
            .collect()
    }

    const HEAL_PROJECT: &str = "project-54";

    async fn heal_test_db() -> DbPool {
        let pool = db::init_pool(":memory:").await.unwrap();
        db::migrate(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path)
             VALUES (?, ?, ?, 'local', '/tmp/project-54')",
        )
        .bind(HEAL_PROJECT)
        .bind(HEAL_PROJECT)
        .bind(HEAL_PROJECT)
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    /// The heal that started this: a provider that has been failing for
    /// months must cost ONE call, not one per row. Before the guard, the
    /// heal ground through every vectorless row, spending a provider call
    /// each to learn the same answer, and reported failures instead of a
    /// reason.
    #[tokio::test]
    async fn a_failing_provider_costs_the_heal_one_probe_not_one_call_per_row() {
        use std::sync::atomic::Ordering;

        let pool = heal_test_db().await;
        let (embeddings, hits, server) = failing_embeddings().await;

        // Arm the breaker the way real work does, then forget the cost.
        for _ in 0..3 {
            let _ = embeddings.embed_single("real work").await;
        }
        assert!(embeddings.is_in_error_state().await);
        hits.store(0, Ordering::SeqCst);

        let (service, guard) = heal_service(pool.clone(), embeddings);
        let project = db::get_project(&pool, HEAL_PROJECT).await.unwrap();

        let report = service
            .heal_missing_rows(
                &guard,
                WorkOrigin::SelfInitiated,
                &project,
                rows(25),
                "job-54",
                |_, _| {},
            )
            .await
            .expect("a refusal is a normal outcome, never an error");

        assert_eq!(
            report.guard_refusal.as_ref().map(|r| r.code),
            Some(crate::services::RefusalCode::EmbeddingProviderFailing)
        );
        assert_eq!(report.reembedded, 0);
        assert_eq!(report.failed, 0, "a refusal is not 25 failed rows");
        assert_eq!(report.rows_missing, 25, "the report still says what it found");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "one probe for the pass, not one call per row"
        );

        server.abort();
    }

    /// Above the bound the heal stops even with a healthy provider: more
    /// than SELF_INITIATED_REEMBED_BOUND rows is work a person asks for.
    /// Nothing is probed — the size answers it.
    #[tokio::test]
    async fn a_heal_above_the_bound_is_refused_without_probing() {
        use std::sync::atomic::Ordering;

        let pool = heal_test_db().await;
        let (embeddings, hits, server) = failing_embeddings().await;
        let (service, guard) = heal_service(pool.clone(), embeddings);
        let project = db::get_project(&pool, HEAL_PROJECT).await.unwrap();

        let over = crate::services::SELF_INITIATED_REEMBED_BOUND as usize + 1;
        let report = service
            .heal_missing_rows(
                &guard,
                WorkOrigin::SelfInitiated,
                &project,
                rows(over),
                "job-54",
                |_, _| {},
            )
            .await
            .unwrap();

        assert_eq!(
            report.guard_refusal.as_ref().map(|r| r.code),
            Some(crate::services::RefusalCode::ScopeExceedsBound)
        );
        assert_eq!(report.reembedded, 0);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the breaker is closed, so the healthy path never probes"
        );

        // The same heal asked for by a person is not refused: it gets past
        // the bound and fails on the dead vector store instead, which is
        // proof it went on to do the work.
        let asked = service
            .heal_missing_rows(
                &guard,
                WorkOrigin::OperatorRequest,
                &project,
                rows(over),
                "job-54",
                |_, _| {},
            )
            .await;
        assert!(asked.is_err(), "an operator heal proceeds past the bound");

        server.abort();
    }
}
