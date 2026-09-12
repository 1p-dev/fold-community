//! File Access Routes
//!
//! Direct file reading for project codebases, with optional line ranges.
//!
//! Routes:
//! - GET /projects/:project_id/files/*path - Read a file

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    middleware,
    response::Response,
    routing::get,
    Router,
};
use serde::{Deserialize, Serialize};

use crate::db;
use crate::middleware::require_project_read;
use crate::{AppState, Error, Result};

/// Floor on the size this endpoint will serve.
///
/// The effective limit is the project's own `max_file_bytes`, so a file the
/// indexer read can always be read back; this floor only keeps a project
/// that has lowered its index cap from also losing plain file access.
const MIN_SERVE_SIZE: u64 = 10 * 1024 * 1024;

/// Maximum lines returned in a single request.
const MAX_LINES: usize = 5000;

// ── Public types (shared with MCP executor) ─────────────────────────

/// Parameters for reading a file with optional line slicing.
#[derive(Debug, Clone, Default)]
pub struct FileReadParams {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub numbered: bool,
}

/// Result of reading a file.
#[derive(Debug, Serialize)]
pub struct FileReadResult {
    pub content: String,
    pub total_lines: usize,
    pub file_size: u64,
    pub content_type: String,
    pub is_binary: bool,
}

// ── Core logic (used by both REST and MCP) ──────────────────────────

/// Read a file from a project, enforcing security and size limits.
pub async fn read_file_from_project(
    db: &db::DbPool,
    project_id_or_slug: &str,
    file_path: &str,
    params: FileReadParams,
) -> Result<FileReadResult> {
    // Validate mutually exclusive params
    validate_params(&params)?;

    // Resolve project
    let project = db::get_project_by_id_or_slug(db, project_id_or_slug).await?;

    // Build paths
    let project_root = std::path::PathBuf::from(&project.root_path);
    let full_path = project_root.join(file_path);

    // Security: canonicalize and verify containment
    let canonical_root = project_root
        .canonicalize()
        .map_err(|e| Error::Internal(format!("Failed to resolve project root: {}", e)))?;
    let canonical_path = full_path
        .canonicalize()
        .map_err(|_| Error::FileNotFound(format!("File not found: {}", file_path)))?;

    if !canonical_path.starts_with(&canonical_root) {
        return Err(Error::Validation("Invalid file path".into()));
    }

    // Check it's a file, not a directory
    let metadata = tokio::fs::metadata(&canonical_path)
        .await
        .map_err(|_| Error::FileNotFound(format!("File not found: {}", file_path)))?;
    if metadata.is_dir() {
        return Err(Error::Validation("Path is a directory, not a file".into()));
    }

    // Size check. Tracks the project's index cap: a 25 MB export that was
    // indexed must not be unreadable through the API that serves it (#43).
    let max_size = project.effective_max_file_bytes().max(MIN_SERVE_SIZE);
    let file_size = metadata.len();
    if file_size > max_size {
        return Err(Error::FileTooLarge {
            max_size: max_size as usize,
        });
    }

    // Detect MIME type
    let content_type = mime_guess::from_path(file_path)
        .first_or_octet_stream()
        .to_string();

    // Read file
    let bytes = tokio::fs::read(&canonical_path)
        .await
        .map_err(|e| Error::FileNotFound(format!("Failed to read file: {}", e)))?;

    // Binary detection: scan first 8KB for null bytes
    let is_binary = is_binary_content(&bytes);

    if is_binary {
        return Ok(FileReadResult {
            content: String::new(),
            total_lines: 0,
            file_size,
            content_type,
            is_binary: true,
        });
    }

    // Convert to string
    let text = String::from_utf8_lossy(&bytes);

    // Apply line slicing
    let (content, total_lines) = slice_lines(&text, &params);

    Ok(FileReadResult {
        content,
        total_lines,
        file_size,
        content_type,
        is_binary: false,
    })
}

// ── Helpers ─────────────────────────────────────────────────────────

fn validate_params(params: &FileReadParams) -> Result<()> {
    let has_offset_limit = params.offset.is_some() || params.limit.is_some();
    let has_head = params.head.is_some();
    let has_tail = params.tail.is_some();

    let modes = [has_offset_limit, has_head, has_tail]
        .iter()
        .filter(|&&x| x)
        .count();
    if modes > 1 {
        return Err(Error::Validation(
            "offset/limit, head, and tail are mutually exclusive".into(),
        ));
    }
    Ok(())
}

fn is_binary_content(bytes: &[u8]) -> bool {
    let check_len = bytes.len().min(8192);
    bytes[..check_len].contains(&0)
}

fn slice_lines(text: &str, params: &FileReadParams) -> (String, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();

    let (selected, base_line_number) = if let Some(head) = params.head {
        let end = head.min(total);
        (&lines[..end], 1)
    } else if let Some(tail) = params.tail {
        let start = total.saturating_sub(tail);
        (&lines[start..], start + 1)
    } else if let Some(offset) = params.offset {
        let start = offset.saturating_sub(1).min(total); // 1-indexed
        let limit = params.limit.unwrap_or(MAX_LINES).min(MAX_LINES);
        let end = (start + limit).min(total);
        (&lines[start..end], offset)
    } else {
        // No slicing -- cap at MAX_LINES
        let limit = params.limit.unwrap_or(MAX_LINES).min(MAX_LINES);
        let end = limit.min(total);
        (&lines[..end], 1)
    };

    let output = if params.numbered {
        selected
            .iter()
            .enumerate()
            .map(|(i, line)| format!("{:>6}\t{}", base_line_number + i, line))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        selected.join("\n")
    };

    (output, total)
}

// ── REST endpoint ───────────────────────────────────────────────────

/// Build file access routes (project-scoped).
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/*path", get(read_file))
        .layer(middleware::from_fn_with_state(state, require_project_read))
}

#[derive(Debug, Deserialize)]
struct FilePathParams {
    project_id: String,
    path: String,
}

#[derive(Debug, Deserialize, Default)]
struct ReadFileQuery {
    offset: Option<usize>,
    limit: Option<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    numbered: Option<bool>,
}

#[axum::debug_handler]
async fn read_file(
    State(state): State<AppState>,
    Path(params): Path<FilePathParams>,
    Query(query): Query<ReadFileQuery>,
) -> Result<Response> {
    let read_params = FileReadParams {
        offset: query.offset,
        limit: query.limit,
        head: query.head,
        tail: query.tail,
        numbered: query.numbered.unwrap_or(false),
    };

    let result =
        read_file_from_project(&state.db, &params.project_id, &params.path, read_params).await?;

    if result.is_binary {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_string(&serde_json::json!({
                    "binary": true,
                    "file_size": result.file_size,
                    "content_type": result.content_type,
                }))
                .unwrap(),
            ))
            .unwrap());
    }

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header("X-Total-Lines", result.total_lines.to_string())
        .header("X-File-Size", result.file_size.to_string())
        .header("X-Content-Type", &result.content_type)
        .body(Body::from(result.content))
        .unwrap())
}
