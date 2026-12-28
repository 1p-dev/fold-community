//! Chunker service for semantic code and text chunking.
//!
//! Uses tree-sitter for AST-based code chunking and custom splitters
//! for markdown and plain text.
//!
//! # Example
//!
//! ```rust
//! use fold_chunker::{ChunkerService, ChunkStrategy};
//!
//! let service = ChunkerService::new();
//! let sections = service.sections("fn hello() {\n    greet();\n}\n", "rust");
//! ```

use regex::Regex;
use tracing::{debug, info, warn};

mod sections;

pub use sections::{MAX_CODE_SECTION_BYTES, MAX_TEXT_SECTION_BYTES};

/// Chunking strategy based on file type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkStrategy {
    /// AST-based chunking using tree-sitter
    TreeSitter,
    /// Heading-based chunking for markdown
    HeadingBased,
    /// Semantic text chunking using text-splitter (sentence/paragraph boundaries)
    SemanticText,
    /// Paragraph-based chunking for plain text (legacy fallback)
    ParagraphBased,
    /// Line-based fallback with overlap
    LineBased,
}

/// Lower bound on [`ChunkerConfig::max_chunk_bytes`].
///
/// Byte cuts land on a UTF-8 boundary at or below the budget, so a budget
/// smaller than the longest single character could produce an empty piece
/// and stall the walk. A kilobyte is far above that and still far below
/// any useful setting.
const MIN_CHUNK_BYTES: usize = 1024;

/// Largest index at or below `index` that starts a UTF-8 character.
///
/// `str::floor_char_boundary` is still unstable, and slicing a multi-byte
/// character in half panics.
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

/// Configuration for the chunker
#[derive(Debug, Clone)]
pub struct ChunkerConfig {
    /// Number of lines per chunk for line-based chunking
    pub line_chunk_size: usize,
    /// Number of overlapping lines between chunks
    pub line_overlap: usize,
    /// Minimum lines for a chunk to be kept
    pub min_chunk_lines: usize,
    /// Maximum lines before splitting large nodes
    pub max_chunk_lines: usize,
    /// Hard byte ceiling on a single chunk, applied to every strategy.
    ///
    /// Line and paragraph windows are bounded by line count, which cuts
    /// nothing on a single-line JSON export or a minified asset: one
    /// "line" can be the whole file. Character-based splitters are no
    /// guarantee either, since a character is up to four bytes. Any chunk
    /// over this budget is cut on bytes at UTF-8 boundaries so nothing
    /// larger than the summariser and embedder accept ever leaves the
    /// chunker.
    pub max_chunk_bytes: usize,
    /// Bytes repeated between consecutive byte-cut pieces, so a construct
    /// straddling a cut still appears whole in one of them.
    pub byte_overlap: usize,
}

impl Default for ChunkerConfig {
    fn default() -> Self {
        Self {
            // line_chunk_size drives both the line-based fallback and the
            // pieces an oversized AST node is split into — keep it near the
            // coalescing target so code chunks stay large either way.
            line_chunk_size: 400,
            line_overlap: 20,
            min_chunk_lines: 3,
            max_chunk_lines: 500,
            // Matches the per-section window the chunk summariser prompts
            // with. Anything beyond it was being silently truncated out of
            // the summary and shipped whole to the embedder.
            max_chunk_bytes: 16_000,
            byte_overlap: 800,
        }
    }
}

/// A semantic chunk of code or text
#[derive(Debug, Clone)]
pub struct CodeChunk {
    /// The actual content of the chunk
    pub content: String,
    /// Type of node: "function", "class", "heading", "paragraph", etc.
    pub node_type: String,
    /// Name of the node if available (function name, heading text, etc.)
    pub node_name: Option<String>,
    /// Starting line number (1-indexed)
    pub start_line: usize,
    /// Ending line number (1-indexed)
    pub end_line: usize,
    /// Starting byte offset
    pub start_byte: usize,
    /// Ending byte offset
    pub end_byte: usize,
}

/// Service for chunking source code and text files
pub struct ChunkerService {
    /// Configuration
    config: ChunkerConfig,
    /// Semantic markdown splitter (heading-aware, respects structure)
    md_splitter: text_splitter::MarkdownSplitter<text_splitter::Characters>,
    /// Semantic text splitter for prose/plain text (sentence/paragraph boundaries)
    text_splitter: text_splitter::TextSplitter<text_splitter::Characters>,
}

impl ChunkerService {
    /// Create a new chunker service with default config
    pub fn new() -> Self {
        Self::with_config(ChunkerConfig::default())
    }

    /// Create a new chunker service with custom config
    pub fn with_config(config: ChunkerConfig) -> Self {
        // Target ~8000 chars per chunk, allow range 4000..16000 for natural boundaries.
        // text-splitter will split at the highest semantic level that fits:
        // sentences > words > graphemes, preferring paragraph breaks (double newlines).
        let text_splitter = text_splitter::TextSplitter::new(4000..16000);

        // Markdown splitter: same range, but aware of heading hierarchy,
        // code blocks, lists, and other markdown structure.
        let md_splitter = text_splitter::MarkdownSplitter::new(4000..16000);

        Self {
            config,
            md_splitter,
            text_splitter,
        }
    }

    /// Cut content the way index format 1 did.
    ///
    /// New and changed files are cut by [`ChunkerService::sections`]. This
    /// stays, unchanged, because files indexed before it keep the chunks they
    /// have until they change, and rebuilding one of their vectors needs the
    /// exact text its chunk held.
    pub fn chunk(&self, content: &str, language: &str) -> Vec<CodeChunk> {
        let strategy = self.select_strategy(language);
        debug!(language = %language, strategy = ?strategy, "Chunking content");

        let chunks = match strategy {
            ChunkStrategy::TreeSitter => self.chunk_ast(content, language),
            ChunkStrategy::HeadingBased => self.chunk_markdown(content),
            ChunkStrategy::SemanticText => self.chunk_text(content),
            ChunkStrategy::ParagraphBased => self.chunk_paragraphs(content),
            ChunkStrategy::LineBased => self.chunk_lines(content),
        };

        // A strategy can legitimately find nothing: a one-line note, or a
        // file whose grammar yields no meaningful nodes. The indexer
        // indexes those raw, embedding the whole content as one memory,
        // which is fine while the file is small and catastrophic when it
        // is a 40 MB export. Over the budget, cut it on bytes instead of
        // letting an unbounded string reach the embedder.
        let budget = self.config.max_chunk_bytes.max(MIN_CHUNK_BYTES);
        if chunks.is_empty() && content.len() > budget {
            warn!(
                size = content.len(),
                budget,
                "No chunks from the strategy for an oversize file, falling back to byte cuts"
            );
            return self.enforce_byte_budget(vec![CodeChunk {
                content: content.to_string(),
                node_type: "bytes".to_string(),
                node_name: None,
                start_line: 1,
                end_line: content.lines().count().max(1),
                start_byte: 0,
                end_byte: content.len(),
            }]);
        }

        self.enforce_byte_budget(chunks)
    }

    /// Cut any chunk that exceeds the byte budget into byte-bounded pieces.
    ///
    /// Runs after every strategy rather than inside each one: line and
    /// paragraph windows are bounded by line count and the semantic
    /// splitters by character count, so none of them can promise a byte
    /// ceiling. A single-line 40 MB export produces exactly one line-based
    /// chunk today, and it goes to the summariser and the embedder whole.
    ///
    /// Chunks within budget — the overwhelming majority — pass through
    /// untouched and unallocated.
    fn enforce_byte_budget(&self, chunks: Vec<CodeChunk>) -> Vec<CodeChunk> {
        let budget = self.config.max_chunk_bytes.max(MIN_CHUNK_BYTES);
        if chunks.iter().all(|c| c.content.len() <= budget) {
            return chunks;
        }

        let mut result = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            if chunk.content.len() <= budget {
                result.push(chunk);
                continue;
            }

            let pieces = self.split_on_bytes(&chunk.content);
            info!(
                node_type = %chunk.node_type,
                start_line = chunk.start_line,
                bytes = chunk.content.len(),
                budget,
                pieces = pieces.len(),
                "Chunk over byte budget, cutting on byte boundaries"
            );

            for (part, (offset, text)) in pieces.into_iter().enumerate() {
                // Line numbers are relative to the chunk's own start: count
                // the newlines the cut skipped past, then the ones inside it.
                let start_line = chunk.start_line + chunk.content[..offset].matches('\n').count();
                let end_line = (start_line + text.matches('\n').count()).min(chunk.end_line);
                result.push(CodeChunk {
                    node_type: format!("{}_bytes{}", chunk.node_type, part + 1),
                    node_name: chunk
                        .node_name
                        .clone()
                        .map(|n| format!("{} (bytes part {})", n, part + 1)),
                    start_line,
                    end_line: end_line.max(start_line),
                    start_byte: chunk.start_byte + offset,
                    end_byte: chunk.start_byte + offset + text.len(),
                    content: text.to_string(),
                });
            }
        }
        result
    }

    /// Cut `text` into overlapping pieces of at most `max_chunk_bytes`,
    /// each starting and ending on a UTF-8 character boundary.
    ///
    /// Returns `(byte offset into text, piece)` pairs. Cuts round *down* to
    /// a boundary so no piece can exceed the budget; the budget's kilobyte
    /// floor keeps a rounded-down cut from ever landing back on the cursor.
    /// The cursor is checked for forward progress on every turn regardless:
    /// the overlap arithmetic in `split_large_chunk` once walked backwards
    /// and looped until the process had allocated 13 GiB.
    fn split_on_bytes<'a>(&self, text: &'a str) -> Vec<(usize, &'a str)> {
        let budget = self.config.max_chunk_bytes.max(MIN_CHUNK_BYTES);
        let overlap = self.config.byte_overlap.min(budget / 2);
        let stride = budget - overlap;

        let mut pieces = Vec::new();
        let mut start = 0usize;
        while start < text.len() {
            let end = floor_char_boundary(text, (start + budget).min(text.len()));
            if end <= start {
                break;
            }
            pieces.push((start, &text[start..end]));
            if end >= text.len() {
                break;
            }
            let next = floor_char_boundary(text, (start + stride).min(end));
            if next <= start {
                break;
            }
            start = next;
        }
        pieces
    }

    /// Select chunking strategy based on language
    pub fn select_strategy(&self, language: &str) -> ChunkStrategy {
        match language.to_lowercase().as_str() {
            // Systems languages
            "rust" | "c" | "cpp" | "c++" | "cc" | "cxx" | "zig" |
            // JVM languages
            "java" | "kotlin" | "kt" | "scala" |
            // .NET languages
            "csharp" | "cs" | "c#" |
            // Scripting languages
            "python" | "py" | "ruby" | "rb" | "php" | "lua" | "elixir" | "ex" | "exs" |
            "bash" | "sh" | "shell" | "zsh" |
            // Web languages
            "javascript" | "js" | "typescript" | "ts" | "tsx" | "jsx" |
            "html" | "htm" | "css" | "scss" | "sass" |
            // Mobile languages
            "swift" |
            // Other
            "go" | "golang" |
            // Data/config formats
            "json" | "toml" | "yaml" | "yml" => ChunkStrategy::TreeSitter,
            "markdown" | "md" => ChunkStrategy::HeadingBased,
            "" | "text" | "txt" => ChunkStrategy::SemanticText,
            _ => ChunkStrategy::LineBased,
        }
    }

    // =========================================================================
    // Tree-sitter AST Chunking
    // =========================================================================

    /// Parse code with tree-sitter and return its interesting nodes in source
    /// order, not overlapping. `None` when the file is too large, has no
    /// grammar, or does not parse in time.
    fn parse_nodes(&self, content: &str, language: &str) -> Option<Vec<CodeChunk>> {
        // Guard: skip tree-sitter for very large files to avoid pathological
        // grammar cases that can cause multi-GB allocations (see OOM on
        // fold-chunker/src/lib.rs where tree-sitter-rust tried to allocate 13 GiB).
        const MAX_TREE_SITTER_BYTES: usize = 512 * 1024; // 512 KB
        if content.len() > MAX_TREE_SITTER_BYTES {
            warn!(
                language = %language,
                size = content.len(),
                limit = MAX_TREE_SITTER_BYTES,
                "File too large for tree-sitter, falling back to line-based"
            );
            return None;
        }

        // Create a FRESH parser each time instead of reusing cached ones.
        // Reused parsers caused multi-GB memory consumption on certain Rust
        // files, likely due to accumulated internal state in the C scanner.
        let mut parser = self.create_parser(language)?;

        // Enforce a parse timeout via progress callback to prevent pathological
        // grammars from running indefinitely and consuming gigabytes of memory.
        debug!(language = %language, size = content.len(), "Tree-sitter parse starting");
        let parse_start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(10);
        let bytes = content.as_bytes();
        let mut progress = |_: &tree_sitter::ParseState| parse_start.elapsed() >= timeout;
        let options = tree_sitter::ParseOptions::new().progress_callback(&mut progress);
        let tree = match parser.parse_with_options(
            &mut |i, _| bytes.get(i..).unwrap_or_default(),
            None,
            Some(options),
        ) {
            Some(t) => t,
            None => {
                warn!(
                    language = %language,
                    size = content.len(),
                    "Tree-sitter parse failed or timed out, falling back to line-based"
                );
                return None;
            }
        };

        let parse_ms = parse_start.elapsed().as_millis();
        info!(
            language = %language,
            size = content.len(),
            parse_ms = %parse_ms,
            "Tree-sitter parse completed"
        );

        let interesting_types = self.interesting_node_types(language);
        let mut nodes = Vec::new();
        self.extract_nodes(&tree.root_node(), bytes, &interesting_types, &mut nodes);
        Some(nodes)
    }

    /// Chunk code using tree-sitter AST
    fn chunk_ast(&self, content: &str, language: &str) -> Vec<CodeChunk> {
        let Some(mut chunks) = self.parse_nodes(content, language) else {
            return self.chunk_lines(content);
        };
        let nodes_extracted = chunks.len();

        // Filter out tiny chunks
        chunks.retain(|c| c.end_line - c.start_line + 1 >= self.config.min_chunk_lines);
        let after_filter = chunks.len();

        // Coalesce consecutive chunks up toward the target size. Without this
        // each small AST node (a 20-line function, a one-line export) becomes
        // its own chunk and its own LLM summary call. Packing them into
        // ~max_chunk_lines sections cuts the per-file LLM round-trips and gives
        // the summariser more context per call.
        let chunks = self.coalesce_chunks(chunks, content);
        debug!(
            language = %language,
            nodes_extracted,
            after_filter,
            after_coalesce = chunks.len(),
            target_lines = self.config.max_chunk_lines,
            "Chunk pipeline stage counts"
        );

        // Split very large chunks
        let mut final_chunks = Vec::new();
        for chunk in chunks {
            if chunk.end_line - chunk.start_line + 1 > self.config.max_chunk_lines {
                final_chunks.extend(self.split_large_chunk(&chunk, content));
            } else {
                final_chunks.push(chunk);
            }
        }

        // If tree-sitter found no interesting nodes but the file has real
        // content (e.g. data-only files with const arrays, re-export barrels),
        // fall back to line-based chunking so the file is still indexed.
        if final_chunks.is_empty() && content.lines().count() >= self.config.min_chunk_lines {
            debug!(language = %language, "No AST nodes found, falling back to line-based");
            return self.chunk_lines(content);
        }

        let max_span = final_chunks
            .iter()
            .map(|c| c.end_line - c.start_line + 1)
            .max()
            .unwrap_or(0);
        let total_span: usize = final_chunks
            .iter()
            .map(|c| c.end_line - c.start_line + 1)
            .sum();
        debug!(
            language = %language,
            chunks = final_chunks.len(),
            max_span,
            avg_span = if final_chunks.is_empty() { 0 } else { total_span / final_chunks.len() },
            "AST chunking complete"
        );
        final_chunks
    }

    /// Create a tree-sitter parser for the given language
    fn create_parser(&self, language: &str) -> Option<tree_sitter::Parser> {
        let ts_language: tree_sitter::Language = match language.to_lowercase().as_str() {
            // Systems languages
            "rust" => tree_sitter_rust::LANGUAGE.into(),
            "c" => tree_sitter_c::LANGUAGE.into(),
            "cpp" | "c++" | "cc" | "cxx" => tree_sitter_cpp::LANGUAGE.into(),
            "zig" => tree_sitter_zig::LANGUAGE.into(),
            // JVM languages
            "java" => tree_sitter_java::LANGUAGE.into(),
            "kotlin" | "kt" => tree_sitter_kotlin_ng::LANGUAGE.into(),
            "scala" => tree_sitter_scala::LANGUAGE.into(),
            // .NET languages
            "csharp" | "cs" | "c#" => tree_sitter_c_sharp::LANGUAGE.into(),
            // Scripting languages
            "python" | "py" => tree_sitter_python::LANGUAGE.into(),
            "ruby" | "rb" => tree_sitter_ruby::LANGUAGE.into(),
            "php" => tree_sitter_php::LANGUAGE_PHP.into(),
            "lua" => tree_sitter_lua::LANGUAGE.into(),
            "elixir" | "ex" | "exs" => tree_sitter_elixir::LANGUAGE.into(),
            "bash" | "sh" | "shell" | "zsh" => tree_sitter_bash::LANGUAGE.into(),
            // Web languages
            "typescript" | "ts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
            "javascript" | "js" | "jsx" => tree_sitter_javascript::LANGUAGE.into(),
            "html" | "htm" => tree_sitter_html::LANGUAGE.into(),
            "css" | "scss" | "sass" => tree_sitter_css::LANGUAGE.into(),
            // Mobile languages
            "swift" => tree_sitter_swift::LANGUAGE.into(),
            // Other
            "go" | "golang" => tree_sitter_go::LANGUAGE.into(),
            // Data/config formats
            "json" => tree_sitter_json::LANGUAGE.into(),
            "toml" => tree_sitter_toml_ng::LANGUAGE.into(),
            "yaml" | "yml" => tree_sitter_yaml::LANGUAGE.into(),
            _ => {
                warn!(
                    language = %language,
                    "No tree-sitter grammar wired for language, falling back to line-based"
                );
                return None;
            }
        };

        let mut parser = tree_sitter::Parser::new();
        if let Err(err) = parser.set_language(&ts_language) {
            warn!(
                language = %language,
                abi_version = ts_language.abi_version(),
                error = %err,
                "Failed to load tree-sitter grammar, falling back to line-based"
            );
            return None;
        }
        Some(parser)
    }

    /// Get interesting node types for a language
    fn interesting_node_types(&self, language: &str) -> Vec<&'static str> {
        match language.to_lowercase().as_str() {
            // Systems languages
            "rust" => vec![
                "function_item",
                "impl_item",
                "struct_item",
                "enum_item",
                "trait_item",
                "mod_item",
                "macro_definition",
            ],
            "c" => vec![
                "function_definition",
                "struct_specifier",
                "enum_specifier",
                "type_definition",
                "preproc_function_def",
            ],
            "cpp" | "c++" | "cc" | "cxx" => vec![
                "function_definition",
                "class_specifier",
                "struct_specifier",
                "enum_specifier",
                "namespace_definition",
                "template_declaration",
                "type_definition",
            ],
            "zig" => vec![
                "function_declaration",
                "container_declaration",
                "test_declaration",
            ],
            // JVM languages
            "java" => vec![
                "method_declaration",
                "class_declaration",
                "interface_declaration",
                "enum_declaration",
                "constructor_declaration",
                "annotation_type_declaration",
            ],
            "kotlin" | "kt" => vec![
                "function_declaration",
                "class_declaration",
                "object_declaration",
                "interface_declaration",
                "property_declaration",
            ],
            "scala" => vec![
                "function_definition",
                "class_definition",
                "object_definition",
                "trait_definition",
                "val_definition",
            ],
            // .NET languages
            "csharp" | "cs" | "c#" => vec![
                "method_declaration",
                "class_declaration",
                "struct_declaration",
                "interface_declaration",
                "enum_declaration",
                "namespace_declaration",
                "property_declaration",
                "constructor_declaration",
                "record_declaration",
            ],
            // Scripting languages
            "python" | "py" => vec![
                "function_definition",
                "class_definition",
                "decorated_definition",
            ],
            "ruby" | "rb" => vec!["method", "singleton_method", "class", "module"],
            "php" => vec![
                "function_definition",
                "method_declaration",
                "class_declaration",
                "interface_declaration",
                "trait_declaration",
                "namespace_definition",
            ],
            "lua" => vec![
                "function_declaration",
                "function_definition",
                "local_function",
            ],
            "elixir" | "ex" | "exs" => vec![
                "call", // def, defp, defmodule are all calls in Elixir AST
            ],
            "bash" | "sh" | "shell" | "zsh" => vec!["function_definition"],
            // Web languages
            "typescript" | "ts" => vec![
                "function_declaration",
                "class_declaration",
                "interface_declaration",
                "type_alias_declaration",
                "method_definition",
                "export_statement",
                "enum_declaration",
            ],
            "tsx" => vec![
                "function_declaration",
                "class_declaration",
                "interface_declaration",
                "type_alias_declaration",
                "method_definition",
                "export_statement",
                "enum_declaration",
                "jsx_element",
            ],
            "javascript" | "js" => vec![
                "function_declaration",
                "class_declaration",
                "method_definition",
                "export_statement",
            ],
            "jsx" => vec![
                "function_declaration",
                "class_declaration",
                "method_definition",
                "export_statement",
                "jsx_element",
            ],
            "html" | "htm" => vec!["element", "script_element", "style_element"],
            "css" | "scss" | "sass" => vec![
                "rule_set",
                "media_statement",
                "keyframes_statement",
                "import_statement",
            ],
            // Mobile languages
            "swift" => vec![
                "function_declaration",
                "class_declaration",
                "struct_declaration",
                "enum_declaration",
                "protocol_declaration",
                "extension_declaration",
            ],
            // Other
            "go" | "golang" => vec![
                "function_declaration",
                "method_declaration",
                "type_declaration",
            ],
            // Data/config formats - use document-level chunking
            "json" => vec!["object", "array"],
            "toml" => vec!["table", "table_array_element"],
            "yaml" | "yml" => vec!["block_mapping", "block_sequence"],
            _ => vec![],
        }
    }

    /// Recursively extract interesting nodes from AST
    /// Walk the AST iteratively (not recursively) to avoid blowing the
    /// tokio worker thread stack on deeply nested code.
    fn extract_nodes(
        &self,
        root: &tree_sitter::Node,
        source: &[u8],
        interesting_types: &[&str],
        chunks: &mut Vec<CodeChunk>,
    ) {
        // Use tree-sitter's cursor for iterative depth-first traversal.
        let mut cursor = root.walk();
        let mut depth: u32 = 0;
        const MAX_DEPTH: u32 = 500;

        loop {
            let node = cursor.node();
            let node_type = node.kind();

            if interesting_types.contains(&node_type) {
                let content = std::str::from_utf8(&source[node.start_byte()..node.end_byte()])
                    .unwrap_or("")
                    .to_string();

                let node_name = self.extract_node_name(&node, source);

                chunks.push(CodeChunk {
                    content,
                    node_type: self.normalise_node_type(node_type),
                    node_name,
                    start_line: node.start_position().row + 1,
                    end_line: node.end_position().row + 1,
                    start_byte: node.start_byte(),
                    end_byte: node.end_byte(),
                });
                // Don't descend into interesting nodes (they are the chunks).
            } else if depth < MAX_DEPTH && cursor.goto_first_child() {
                depth += 1;
                continue;
            }

            // Move to next sibling, or walk back up to parent's sibling.
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return; // Back at root — done.
                }
                depth = depth.saturating_sub(1);
            }
        }
    }

    /// Extract the name of a node (function name, class name, etc.)
    fn extract_node_name(&self, node: &tree_sitter::Node, source: &[u8]) -> Option<String> {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            let kind = child.kind();
            if kind == "identifier"
                || kind == "name"
                || kind == "type_identifier"
                || kind == "property_identifier"
            {
                return std::str::from_utf8(&source[child.start_byte()..child.end_byte()])
                    .ok()
                    .map(String::from);
            }
        }
        None
    }

    /// Normalise tree-sitter node types to simpler names
    fn normalise_node_type(&self, node_type: &str) -> String {
        match node_type {
            // Functions
            "function_item"
            | "function_declaration"
            | "function_definition"
            | "local_function"
            | "preproc_function_def" => "function",
            // Methods
            "method_definition" | "method_declaration" | "method" | "singleton_method" => "method",
            // Classes
            "class_declaration" | "class_definition" | "class" | "class_specifier" => "class",
            // Structs
            "struct_item" | "struct_declaration" | "struct_specifier" => "struct",
            // Enums
            "enum_item" | "enum_declaration" | "enum_specifier" => "enum",
            // Interfaces/Protocols/Traits
            "trait_item" | "trait_definition" | "trait_declaration" => "trait",
            "interface_declaration" | "protocol_declaration" => "interface",
            // Implementations/Extensions
            "impl_item" | "extension_declaration" => "impl",
            // Modules/Namespaces
            "mod_item" | "module" | "namespace_definition" | "namespace_declaration" => "module",
            // Types
            "type_alias_declaration" | "type_declaration" | "type_definition" => "type",
            // Records (C#)
            "record_declaration" => "record",
            // Objects (Kotlin, Scala)
            "object_declaration" | "object_definition" => "object",
            // Properties
            "property_declaration" | "val_definition" => "property",
            // Constructors
            "constructor_declaration" => "constructor",
            // Annotations
            "annotation_type_declaration" => "annotation",
            // Macros
            "macro_definition" => "macro",
            // Decorated (Python)
            "decorated_definition" => "decorated",
            // Exports
            "export_statement" => "export",
            // Templates (C++)
            "template_declaration" => "template",
            // Container (Zig)
            "container_declaration" => "container",
            // Tests (Zig)
            "test_declaration" => "test",
            // Elixir calls (def, defmodule, etc.)
            "call" => "definition",
            // HTML elements
            "element" | "script_element" | "style_element" => "element",
            // JSX
            "jsx_element" => "component",
            // CSS
            "rule_set" => "rule",
            "media_statement" => "media",
            "keyframes_statement" => "keyframes",
            "import_statement" => "import",
            // Data formats
            "object" | "block_mapping" | "table" => "object",
            "array" | "block_sequence" | "table_array_element" => "array",
            other => other,
        }
        .to_string()
    }

    /// Coalesce consecutive chunks into larger sections approaching the target
    /// size (`max_chunk_lines`).
    ///
    /// `extract_nodes` emits one chunk per interesting AST node and does not
    /// descend into them, so the input is in source order and non-overlapping.
    /// We greedily grow a group while the span from its first chunk's start to
    /// the candidate's end stays within the target, rebuilding the group's
    /// content from the source line range (this also folds in any interstitial
    /// lines — imports, comments, constants — that sit between the nodes).
    fn coalesce_chunks(&self, chunks: Vec<CodeChunk>, content: &str) -> Vec<CodeChunk> {
        if chunks.len() <= 1 {
            return chunks;
        }

        let target = self.config.max_chunk_lines.max(self.config.min_chunk_lines);
        let lines: Vec<&str> = content.lines().collect();
        let mut result: Vec<CodeChunk> = Vec::with_capacity(chunks.len());

        for chunk in chunks {
            if let Some(group) = result.last_mut() {
                // Merge when the candidate follows the group in source order and
                // the combined span still fits the target.
                let merged_span = chunk.end_line.saturating_sub(group.start_line) + 1;
                if chunk.start_line >= group.start_line && merged_span <= target {
                    group.end_line = chunk.end_line.max(group.end_line);
                    group.end_byte = chunk.end_byte.max(group.end_byte);

                    let start = group.start_line.saturating_sub(1);
                    let end = group.end_line.min(lines.len());
                    if start < end {
                        group.content = lines[start..end].join("\n");
                    }

                    // A multi-node chunk no longer maps to a single named node.
                    // The indexer overwrites node_name with the LLM title anyway.
                    group.node_type = "section".to_string();
                    group.node_name = None;
                    continue;
                }
            }
            result.push(chunk);
        }

        result
    }

    /// Split a large chunk into smaller pieces
    fn split_large_chunk(&self, chunk: &CodeChunk, _full_content: &str) -> Vec<CodeChunk> {
        let lines: Vec<&str> = chunk.content.lines().collect();
        let num_lines = lines.len();

        if num_lines <= self.config.max_chunk_lines {
            return vec![chunk.clone()];
        }

        let stride = self
            .config
            .line_chunk_size
            .saturating_sub(self.config.line_overlap)
            .max(1);
        let mut result = Vec::new();
        let mut i = 0;
        let mut part = 1;

        while i < num_lines {
            let end = (i + self.config.line_chunk_size).min(num_lines);
            let chunk_lines: Vec<&str> = lines[i..end].to_vec();
            let content = chunk_lines.join("\n");

            let start_line = chunk.start_line + i;
            let end_line = chunk.start_line + end - 1;

            result.push(CodeChunk {
                content,
                node_type: format!("{}_part{}", chunk.node_type, part),
                node_name: chunk
                    .node_name
                    .clone()
                    .map(|n| format!("{} (part {})", n, part)),
                start_line,
                end_line,
                start_byte: 0,
                end_byte: 0,
            });

            // Advance by stride (chunk_size - overlap), ensuring forward progress.
            // The old logic used `end.saturating_sub(overlap)` which created an
            // infinite loop when `end` was clamped to `num_lines`.
            i += stride;
            part += 1;
        }

        result
    }

    // =========================================================================
    // Markdown Chunking
    // =========================================================================

    /// Chunk markdown by headings
    fn chunk_markdown(&self, content: &str) -> Vec<CodeChunk> {
        let heading_re = Regex::new(r"^(#{1,6})\s+(.+)").unwrap();

        let raw_chunks: Vec<(usize, &str)> = self.md_splitter.chunk_indices(content).collect();

        if raw_chunks.is_empty() {
            return vec![CodeChunk {
                content: content.to_string(),
                node_type: "document".to_string(),
                node_name: None,
                start_line: 1,
                end_line: content.lines().count(),
                start_byte: 0,
                end_byte: content.len(),
            }];
        }

        let chunks: Vec<CodeChunk> = raw_chunks
            .iter()
            .map(|(byte_offset, text)| {
                let start_line = content[..*byte_offset].lines().count() + 1;
                let chunk_lines = text.lines().count().max(1);
                let end_line = start_line + chunk_lines - 1;

                // Extract the first heading (if any) as the chunk name
                let (node_type, node_name) = text
                    .lines()
                    .find_map(|line| {
                        heading_re.captures(line).map(|caps| {
                            let level = caps.get(1).map(|m| m.as_str().len()).unwrap_or(1);
                            let name = caps
                                .get(2)
                                .map(|m| m.as_str().to_string())
                                .unwrap_or_default();
                            (format!("h{}", level), Some(name))
                        })
                    })
                    .unwrap_or(("markdown".to_string(), None));

                CodeChunk {
                    content: text.to_string(),
                    node_type,
                    node_name,
                    start_line,
                    end_line,
                    start_byte: *byte_offset,
                    end_byte: byte_offset + text.len(),
                }
            })
            .filter(|c| c.end_line - c.start_line + 1 >= self.config.min_chunk_lines)
            .collect();

        debug!(chunks = chunks.len(), "Markdown chunking complete");
        chunks
    }

    // =========================================================================
    // Semantic Text Chunking (using text-splitter)
    // =========================================================================

    /// Chunk prose/plain text using the text-splitter crate.
    ///
    /// Splits at natural semantic boundaries (sentences, paragraph breaks,
    /// newline sequences) targeting 4000-16000 chars per chunk. Works on any
    /// text -- no special delimiters required.
    fn chunk_text(&self, content: &str) -> Vec<CodeChunk> {
        // chunk_indices() returns (byte_offset, &str) pairs
        let raw_chunks: Vec<(usize, &str)> = self.text_splitter.chunk_indices(content).collect();

        if raw_chunks.is_empty() {
            return Vec::new();
        }

        // Pre-compute a line-number lookup from byte offsets.
        let line_starts: Vec<usize> = std::iter::once(0)
            .chain(
                content
                    .bytes()
                    .enumerate()
                    .filter(|(_, b)| *b == b'\n')
                    .map(|(i, _)| i + 1),
            )
            .collect();

        let byte_to_line = |byte_offset: usize| -> usize {
            // Binary search for the line containing this byte offset (1-indexed)
            match line_starts.binary_search(&byte_offset) {
                Ok(idx) => idx + 1,
                Err(idx) => idx, // idx is the line number (1-indexed)
            }
        };

        let chunks: Vec<CodeChunk> = raw_chunks
            .into_iter()
            .map(|(start_byte, text)| {
                let end_byte = start_byte + text.len();
                let start_line = byte_to_line(start_byte);
                let end_line = byte_to_line(end_byte.saturating_sub(1)).max(start_line);

                // Extract a title from the first non-blank line
                let title = text.lines().find(|l| !l.trim().is_empty()).map(|l| {
                    let t = l.trim();
                    if t.len() <= 120 {
                        t.to_string()
                    } else {
                        format!(
                            "{}...",
                            &t[..t.char_indices().nth(80).map(|(i, _)| i).unwrap_or(t.len())]
                        )
                    }
                });

                CodeChunk {
                    content: text.to_string(),
                    node_type: "text".to_string(),
                    node_name: title,
                    start_line,
                    end_line,
                    start_byte,
                    end_byte,
                }
            })
            .collect();

        debug!(chunks = chunks.len(), "Semantic text chunking complete");
        chunks
    }

    // =========================================================================
    // Paragraph Chunking
    // =========================================================================

    /// Chunk text by paragraphs
    fn chunk_paragraphs(&self, content: &str) -> Vec<CodeChunk> {
        let mut chunks = Vec::new();

        // Split on double newlines
        let paragraphs: Vec<&str> = content.split("\n\n").collect();

        let mut current_chunk = Vec::new();
        let mut current_lines = 0;
        let mut start_line = 1;
        let mut line_offset = 1;

        for para in paragraphs {
            let para_lines = para.lines().count();

            // If adding this paragraph would exceed max, flush current
            if current_lines + para_lines > self.config.line_chunk_size && !current_chunk.is_empty()
            {
                let content_str = current_chunk.join("\n\n");
                chunks.push(CodeChunk {
                    content: content_str,
                    node_type: "paragraph".to_string(),
                    node_name: None,
                    start_line,
                    end_line: line_offset - 1,
                    start_byte: 0,
                    end_byte: 0,
                });

                current_chunk.clear();
                current_lines = 0;
                start_line = line_offset;
            }

            current_chunk.push(para);
            current_lines += para_lines;
            line_offset += para_lines + 1; // +1 for the blank line
        }

        // Flush remaining
        if !current_chunk.is_empty() {
            let content_str = current_chunk.join("\n\n");
            chunks.push(CodeChunk {
                content: content_str,
                node_type: "paragraph".to_string(),
                node_name: None,
                start_line,
                end_line: line_offset - 1,
                start_byte: 0,
                end_byte: 0,
            });
        }

        // Filter tiny chunks
        chunks.retain(|c| c.end_line - c.start_line + 1 >= self.config.min_chunk_lines);

        debug!(chunks = chunks.len(), "Paragraph chunking complete");
        chunks
    }

    // =========================================================================
    // Line-based Fallback
    // =========================================================================

    /// Chunk by lines with overlap
    fn chunk_lines(&self, content: &str) -> Vec<CodeChunk> {
        let lines: Vec<&str> = content.lines().collect();
        let num_lines = lines.len();

        if num_lines == 0 {
            return Vec::new();
        }

        let mut chunks = Vec::new();
        let mut i = 0;

        while i < num_lines {
            let end = (i + self.config.line_chunk_size).min(num_lines);
            let chunk_lines: Vec<&str> = lines[i..end].to_vec();
            let content_str = chunk_lines.join("\n");

            chunks.push(CodeChunk {
                content: content_str,
                node_type: "lines".to_string(),
                node_name: None,
                start_line: i + 1,
                end_line: end,
                start_byte: 0,
                end_byte: 0,
            });

            // Move forward, but keep overlap
            let next = end.saturating_sub(self.config.line_overlap);
            if next <= i {
                break;
            }
            i = next;

            // Prevent infinite loop on small content
            if i >= end {
                break;
            }
        }

        debug!(chunks = chunks.len(), "Line-based chunking complete");
        chunks
    }
}

impl Default for ChunkerService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rust_chunking() {
        let service = ChunkerService::new();
        let code = r#"
fn hello() {
    println!("Hello");
}

struct User {
    name: String,
    age: u32,
}

impl User {
    fn new(name: String) -> Self {
        Self { name, age: 0 }
    }
}
"#;

        let chunks = service.chunk(code, "rust");
        assert!(!chunks.is_empty());

        // This small file's AST nodes coalesce into a single section, but the
        // tree-sitter extraction must still have captured all three constructs.
        let all: String = chunks
            .iter()
            .map(|c| c.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("fn hello"), "missing function in {all}");
        assert!(all.contains("struct User"), "missing struct in {all}");
        assert!(all.contains("impl User"), "missing impl in {all}");
    }

    #[test]
    fn test_ast_coalescing_targets_larger_chunks() {
        let service = ChunkerService::new();
        // 100 small functions (~5 lines each). Without coalescing this is 100
        // chunks and 100 LLM calls; with coalescing toward max_chunk_lines it
        // should collapse to a handful of ~200-line sections.
        let mut code = String::new();
        for i in 0..100 {
            code.push_str(&format!(
                "fn func_{i}() {{\n    let x = {i};\n    println!(\"{{}}\", x);\n}}\n\n"
            ));
        }

        let chunks = service.chunk(&code, "rust");

        assert!(
            chunks.len() < 10,
            "expected coalesced sections, got {} chunks",
            chunks.len()
        );
        assert!(!chunks.is_empty());
        for c in &chunks {
            let span = c.end_line - c.start_line + 1;
            assert!(
                span <= service.config.max_chunk_lines,
                "chunk exceeds max: {span} lines"
            );
        }
        // Most sections should be substantial, not tiny slivers.
        let biggest = chunks
            .iter()
            .map(|c| c.end_line - c.start_line + 1)
            .max()
            .unwrap();
        assert!(
            biggest > 100,
            "expected a large section, biggest was {biggest}"
        );
    }

    #[test]
    fn test_markdown_chunking() {
        let service = ChunkerService::new();
        // Short document: fits in a single chunk (below the 4000 char min)
        let md = r#"# Overview

This is the intro.
More text here.

## Installation

Run this command:
```bash
npm install
```

## Usage

Use it like this.
"#;

        let chunks = service.chunk(md, "markdown");
        // Short content should be a single chunk
        assert_eq!(
            chunks.len(),
            1,
            "Short markdown should produce 1 chunk, got {}",
            chunks.len()
        );
        assert!(chunks[0].content.contains("## Installation"));
        assert!(chunks[0].content.contains("## Usage"));
    }

    #[test]
    fn test_markdown_chunking_large() {
        let service = ChunkerService::new();
        // Build a large markdown document that forces multiple chunks
        let mut md = String::from("# Main Title\n\nIntro paragraph.\n\n");
        for i in 0..50 {
            md.push_str(&format!("## Section {}\n\n", i));
            md.push_str(&"Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(20));
            md.push_str("\n\n");
        }

        let chunks = service.chunk(&md, "markdown");
        assert!(
            chunks.len() >= 2,
            "Large markdown should split into multiple chunks, got {}",
            chunks.len()
        );

        // Each chunk should have reasonable byte offsets
        for chunk in &chunks {
            assert!(chunk.start_line >= 1);
            assert!(chunk.end_line >= chunk.start_line);
            assert!(chunk.end_byte > chunk.start_byte);
        }
    }

    #[test]
    fn test_semantic_text_chunking() {
        let service = ChunkerService::new();
        // Build a text long enough that text-splitter will actually split it
        // (our range is 4000..16000 chars, so we need >16000 chars total)
        let paragraph = "The quick brown fox jumps over the lazy dog. \
            This sentence provides additional padding to make the paragraph longer. \
            We need enough text here so that the semantic splitter has something to work with. \
            Each paragraph should be a reasonable size to test boundary detection.\n\n";
        let text = paragraph.repeat(150); // ~150 paragraphs, well over 16000 chars

        let chunks = service.chunk(&text, "text");
        assert!(
            chunks.len() >= 2,
            "Expected multiple chunks, got {}",
            chunks.len()
        );
        assert!(chunks.iter().all(|c| c.node_type == "text"));

        // Every chunk should have line numbers
        for chunk in &chunks {
            assert!(chunk.start_line >= 1);
            assert!(chunk.end_line >= chunk.start_line);
            assert!(chunk.start_byte < chunk.end_byte);
        }
    }

    #[test]
    fn test_semantic_text_short_content() {
        let service = ChunkerService::new();
        // Short text that fits in a single chunk
        let text = "Hello world. This is a short piece of text.";
        let chunks = service.chunk(text, "txt");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].node_type, "text");
        assert_eq!(chunks[0].start_line, 1);
    }

    #[test]
    fn test_semantic_text_preserves_all_content() {
        let service = ChunkerService::new();
        let paragraph = "Sentence one about economics and trade. \
            Sentence two about cooperative ownership models. \
            Sentence three discusses decentralisation in nature.\n\n";
        let text = paragraph.repeat(25);

        let chunks = service.chunk(&text, "");
        // Reassemble and check nothing was lost
        let total_chunk_bytes: usize = chunks.iter().map(|c| c.content.len()).sum();
        // text-splitter may trim whitespace, so allow for some variance
        assert!(
            total_chunk_bytes > text.len() / 2,
            "Chunks should contain most of the original content"
        );
    }

    #[test]
    fn test_strategy_selection() {
        let service = ChunkerService::new();

        assert_eq!(service.select_strategy("rust"), ChunkStrategy::TreeSitter);
        assert_eq!(
            service.select_strategy("typescript"),
            ChunkStrategy::TreeSitter
        );
        assert_eq!(
            service.select_strategy("markdown"),
            ChunkStrategy::HeadingBased
        );
        assert_eq!(service.select_strategy(""), ChunkStrategy::SemanticText);
        assert_eq!(service.select_strategy("txt"), ChunkStrategy::SemanticText);
        assert_eq!(service.select_strategy("unknown"), ChunkStrategy::LineBased);
    }

    // ── Byte-bounded chunking (issue #43) ────────────────────────────

    /// The case from the field: a 40 MB chat export on a single line.
    /// Line windows cannot cut it at all, so before this it left the
    /// chunker as one chunk and went whole to the summariser and embedder.
    #[test]
    fn single_line_export_is_cut_on_bytes() {
        let service = ChunkerService::new();
        let budget = service.config.max_chunk_bytes;
        let content = format!("[{}]", r#"{"role":"user","text":"hi"},"#.repeat(20_000));
        assert_eq!(content.lines().count(), 1, "test fixture must be one line");
        assert!(content.len() > budget * 10);

        let chunks = service.chunk(&content, "json");

        assert!(
            chunks.len() > 10,
            "expected many chunks, got {}",
            chunks.len()
        );
        for chunk in &chunks {
            assert!(
                chunk.content.len() <= budget,
                "chunk of {} bytes exceeds the {} byte budget",
                chunk.content.len(),
                budget
            );
        }
    }

    /// Every strategy goes through the byte budget, including the
    /// character-based splitters: a character is up to four bytes, so a
    /// character limit is not a byte limit.
    #[test]
    fn byte_budget_applies_to_every_strategy() {
        let service = ChunkerService::new();
        let budget = service.config.max_chunk_bytes;
        // No newlines and no sentence breaks: nothing for a line, paragraph
        // or semantic splitter to cut on.
        let content = "\u{4e2d}".repeat(40_000); // 3 bytes each
        assert!(content.len() > budget);

        for language in ["json", "markdown", "text", "unknown"] {
            let chunks = service.chunk(&content, language);
            assert!(!chunks.is_empty(), "{language}: no chunks");
            for chunk in &chunks {
                assert!(
                    chunk.content.len() <= budget,
                    "{}: chunk of {} bytes exceeds the {} byte budget",
                    language,
                    chunk.content.len(),
                    budget
                );
            }
        }
    }

    /// A strategy that finds nothing in a large file must not leave the
    /// whole thing as one raw memory for the embedder: JSON of the wrong
    /// shape yields no AST nodes, and that file was still 40 MB.
    #[test]
    fn oversize_content_with_no_chunks_falls_back_to_byte_cuts() {
        let service = ChunkerService::new();
        let budget = service.config.max_chunk_bytes;
        let content = "\u{4e2d}".repeat(40_000);

        let chunks = service.chunk(&content, "json");

        assert!(!chunks.is_empty(), "an oversize file must produce chunks");
        for chunk in &chunks {
            assert!(chunk.content.len() <= budget);
        }
    }

    /// Cuts land on character boundaries. Every piece must still be whole
    /// characters, not a multi-byte character sliced in half.
    #[test]
    fn byte_cuts_land_on_char_boundaries() {
        let service = ChunkerService::new();
        // 4-byte characters, so a naive cut at the budget would split one.
        let content = "\u{1f600}".repeat(20_000);
        let chunks = service.chunk(&content, "unknown");

        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(
                chunk.content.chars().all(|c| c == '\u{1f600}'),
                "a character was sliced in half"
            );
        }
    }

    /// Content within the budget passes through untouched — the common
    /// path must not be re-chunked or re-labelled.
    #[test]
    fn small_content_is_untouched_by_the_byte_budget() {
        let service = ChunkerService::new();
        let content = "fn main() {\n    println!(\"hi\");\n}\n";
        let chunks = service.chunk(content, "rust");

        assert!(!chunks.is_empty());
        for chunk in &chunks {
            assert!(
                !chunk.node_type.contains("_bytes"),
                "small content should not be byte-cut, got {}",
                chunk.node_type
            );
        }
    }

    /// The overlap arithmetic in split_large_chunk once walked the cursor
    /// backwards and looped until the process had allocated 13 GiB. The
    /// byte walk must always terminate, including at absurd settings.
    #[test]
    fn byte_split_always_terminates() {
        for (max_chunk_bytes, byte_overlap) in
            [(1024, 1024), (1024, 0), (1, 999_999), (usize::MAX, 800)]
        {
            let service = ChunkerService::with_config(ChunkerConfig {
                max_chunk_bytes,
                byte_overlap,
                ..Default::default()
            });
            let content = "x".repeat(200_000);
            let pieces = service.split_on_bytes(&content);
            assert!(!pieces.is_empty());
            // Strictly increasing offsets prove forward progress.
            for pair in pieces.windows(2) {
                assert!(
                    pair[1].0 > pair[0].0,
                    "cursor did not advance at {max_chunk_bytes}/{byte_overlap}"
                );
            }
            let (last_offset, last) = pieces.last().unwrap();
            assert_eq!(last_offset + last.len(), content.len(), "tail was dropped");
        }
    }

    /// Consecutive pieces overlap, so a construct straddling a cut still
    /// appears whole in one of them.
    #[test]
    fn byte_cuts_overlap() {
        let service = ChunkerService::new();
        let content = "y".repeat(100_000);
        let pieces = service.split_on_bytes(&content);

        assert!(pieces.len() > 2);
        for pair in pieces.windows(2) {
            let (start_a, text_a) = pair[0];
            let (start_b, _) = pair[1];
            assert!(
                start_b < start_a + text_a.len(),
                "piece at {start_b} does not overlap the one ending at {}",
                start_a + text_a.len()
            );
        }
    }

    /// Line numbers on byte-cut pieces must still point into the file.
    #[test]
    fn byte_cut_pieces_keep_plausible_line_numbers() {
        let service = ChunkerService::new();
        // Long lines, so a line window blows the byte budget.
        let line = "z".repeat(5_000);
        let content = (0..100)
            .map(|_| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let chunks = service.chunk(&content, "unknown");
        let total_lines = content.lines().count();

        for chunk in &chunks {
            assert!(chunk.start_line >= 1, "line numbers are 1-indexed");
            assert!(chunk.end_line >= chunk.start_line);
            assert!(
                chunk.end_line <= total_lines,
                "chunk ends at line {} but the file has {}",
                chunk.end_line,
                total_lines
            );
        }
    }

    /// Every language wired in `create_parser` must load a tree-sitter parser
    /// and extract AST chunks rather than silently falling back to line-based
    /// chunking (which happened when ABI 15 grammars were rejected by 0.24).
    #[test]
    fn all_wired_languages_use_tree_sitter_not_line_fallback() {
        let service = ChunkerService::new();
        let samples: &[(&str, &str)] = &[
            ("rust", "fn greet(name: &str) {\n    let msg = format!(\"hi {name}\");\n    println!(\"{msg}\");\n}\n"),
            ("c", "int add(int a, int b) {\n    int sum = a + b;\n    return sum;\n}\n"),
            ("cpp", "int add(int a, int b) {\n    int sum = a + b;\n    return sum;\n}\n"),
            ("zig", "pub fn add(a: i32, b: i32) i32 {\n    const sum = a + b;\n    return sum;\n}\n"),
            ("java", "public class Greeter {\n    public String greet() {\n        return \"hi\";\n    }\n}\n"),
            ("kotlin", "class Greeter {\n    fun greet(): String {\n        return \"hi\"\n    }\n}\n"),
            ("scala", "class Greeter {\n  def greet(): String = {\n    \"hi\"\n  }\n}\n"),
            ("csharp", "using System;\n\nnamespace Demo;\n\npublic class Greeter\n{\n    public string Greet()\n    {\n        return \"hi\";\n    }\n}\n"),
            ("python", "def greet(name):\n    msg = f\"hi {name}\"\n    return msg\n"),
            ("ruby", "def greet(name)\n  msg = \"hi #{name}\"\n  msg\nend\n"),
            ("php", "<?php\nfunction greet($name) {\n    $msg = \"hi \" . $name;\n    return $msg;\n}\n"),
            ("lua", "function greet(name)\n  local msg = \"hi \" .. name\n  return msg\nend\n"),
            ("elixir", "defmodule Greeter do\n  def greet(name) do\n    \"hi #{name}\"\n  end\nend\n"),
            ("bash", "greet() {\n  local name=\"$1\"\n  echo \"hi $name\"\n}\n"),
            ("typescript", "function greet(name: string): string {\n  const msg = \"hi \" + name;\n  return msg;\n}\n"),
            ("tsx", "function App(): JSX.Element {\n  const label = \"hi\";\n  return <div>{label}</div>;\n}\n"),
            ("javascript", "function greet(name) {\n  const msg = \"hi \" + name;\n  return msg;\n}\n"),
            ("jsx", "function App() {\n  const label = \"hi\";\n  return <div>{label}</div>;\n}\n"),
            ("html", "<div>\n  <h1>Hello</h1>\n  <p>World</p>\n</div>\n"),
            ("css", ".card {\n  color: black;\n  padding: 8px;\n}\n"),
            ("swift", "func greet(name: String) -> String {\n    let msg = \"hi \\(name)\"\n    return msg\n}\n"),
            ("go", "package main\n\nfunc greet(name string) string {\n\tmsg := \"hi \" + name\n\treturn msg\n}\n"),
            ("json", "{\n  \"name\": \"fold\",\n  \"version\": 1\n}\n"),
            ("toml", "[package]\nname = \"fold\"\nversion = \"0.6.1\"\n"),
            ("yaml", "service:\n  name: fold\n  port: 8765\n"),
        ];

        for &(lang, code) in samples {
            assert_eq!(
                service.select_strategy(lang),
                ChunkStrategy::TreeSitter,
                "{lang}: expected TreeSitter strategy"
            );
            assert!(
                service.create_parser(lang).is_some(),
                "{lang}: create_parser returned None (grammar ABI mismatch?)"
            );
            let chunks = service.chunk(code, lang);
            assert!(
                !chunks.is_empty(),
                "{lang}: expected at least one AST chunk"
            );
            assert!(
                chunks.iter().all(|c| c.node_type != "lines"),
                "{lang}: fell back to line-based chunking (got {:?})",
                chunks.iter().map(|c| &c.node_type).collect::<Vec<_>>()
            );
        }
    }
}
