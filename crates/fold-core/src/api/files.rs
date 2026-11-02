//! File Access Routes
//!
//! Direct file reading for project codebases, with optional line ranges.
//! Only files the project's index holds are served; see
//! [`read_indexed_file`] for the rule and the order of its checks.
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
use sha2::{Digest, Sha256};

use crate::db;
use crate::middleware::require_project_read;
use crate::services::IndexerService;
use crate::{AppState, Error, Result};

/// Floor on the size this endpoint will serve.
///
/// The effective limit is the project's own `max_file_bytes`, so a file the
/// indexer read can always be read back; this floor only keeps a project
/// that has lowered its index cap from also losing plain file access.
const MIN_SERVE_SIZE: u64 = 10 * 1024 * 1024;

/// Maximum lines returned in a single request.
const MAX_LINES: usize = 5000;

/// Longest requested path considered at all, in bytes (Linux's PATH_MAX).
/// Anything longer cannot be an indexed path and is refused before any
/// lookup.
const MAX_PATH_BYTES: usize = 4096;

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

    let bytes = read_indexed_file(db, &project, file_path).await?;
    let file_size = bytes.len() as u64;

    // Detect MIME type
    let content_type = mime_guess::from_path(file_path)
        .first_or_octet_stream()
        .to_string();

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

/// The one refusal for a file that will not be served.
///
/// A path the index does not hold, a file it skipped, a file that is
/// missing, one outside the root and one that changed on disk since it was
/// indexed all get this same error, so a caller learns nothing about what
/// exists on disk.
pub(crate) fn not_indexed() -> Error {
    Error::FileNotFound("no indexed file at this path".into())
}

/// Read a file the project's index holds, or refuse with [`not_indexed`].
///
/// Every route that returns a file's bytes goes through here. A file is
/// served only when all of these hold, in this order:
///
/// 1. `file_path` has the shape the indexer stores (relative, forward
///    slashes, no empty, `.` or `..` segment, no NUL or backslash, at most
///    `MAX_PATH_BYTES`), and the project's current include and exclude
///    patterns admit it.
/// 2. The index holds exactly this path: a real indexed row exists for it,
///    and no skip marker or client-reported skip does. The lookup is byte
///    for byte, so a case, Unicode-normalisation or trailing-dot variant of
///    an indexed name is a different path. Nothing on disk is touched for a
///    path that fails here.
/// 3. The path resolves, through any symlinks, to a regular file inside the
///    canonical project root, and its canonical relative path is the
///    requested path itself. The indexer stores canonical paths, so an
///    indexed file passes and a symlink or any other alias fails.
/// 4. The bytes read hash to a content hash the index recorded for this
///    path. This is the check that still holds when the ones above are
///    fooled: a file replaced, hard-linked or swapped after it was indexed,
///    or between the checks above and the read, is refused unless its
///    bytes are the ones the indexer read.
pub(crate) async fn read_indexed_file(
    db: &db::DbPool,
    project: &db::Project,
    file_path: &str,
) -> Result<Vec<u8>> {
    // 1 and 2: the index decides, before the filesystem is consulted.
    if !is_index_shaped(file_path) || excluded_by_patterns(project, file_path) {
        return Err(not_indexed());
    }
    let indexed_hashes = db::indexed_file_hashes(db, &project.id, file_path).await?;
    if indexed_hashes.is_empty() {
        return Err(not_indexed());
    }

    // 3: canonicalisation, kept as a second layer.
    let project_root = std::path::PathBuf::from(&project.root_path);
    let canonical_root = tokio::fs::canonicalize(&project_root)
        .await
        .map_err(|e| Error::Internal(format!("Failed to resolve project root: {}", e)))?;
    let canonical_path = tokio::fs::canonicalize(project_root.join(file_path))
        .await
        .map_err(|_| not_indexed())?;
    if !canonical_path.starts_with(&canonical_root)
        || relative_path(&canonical_root, &canonical_path).as_deref() != Some(file_path)
    {
        return Err(not_indexed());
    }

    let metadata = tokio::fs::metadata(&canonical_path)
        .await
        .map_err(|_| not_indexed())?;
    if !metadata.is_file() {
        return Err(not_indexed());
    }

    // Size check. Tracks the project's index cap: a 25 MB export that was
    // indexed must not be unreadable through the API that serves it (#43).
    let max_size = project.effective_max_file_bytes().max(MIN_SERVE_SIZE);
    if metadata.len() > max_size {
        return Err(Error::FileTooLarge {
            max_size: max_size as usize,
        });
    }

    let bytes = tokio::fs::read(&canonical_path)
        .await
        .map_err(|_| not_indexed())?;
    if bytes.len() as u64 > max_size {
        return Err(Error::FileTooLarge {
            max_size: max_size as usize,
        });
    }

    // 4: the bytes must be ones the index holds. The hash scans every byte,
    // so it runs on the blocking pool (issue #49).
    let (bytes, digest) = tokio::task::spawn_blocking(move || {
        let digest = hex::encode(Sha256::digest(&bytes));
        (bytes, digest)
    })
    .await
    .map_err(|e| Error::Internal(format!("Hash task failed: {}", e)))?;
    if !indexed_hashes.contains(&digest) {
        return Err(not_indexed());
    }

    Ok(bytes)
}

// ── Helpers ─────────────────────────────────────────────────────────

/// True for a path in the form the indexer stores: relative to the root,
/// forward slashes, every segment a real name.
fn is_index_shaped(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && !path.contains(['\0', '\\'])
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// True when the project's current patterns would keep the indexer away
/// from `rel_path`, decided the way its walker decides: each directory on
/// the way down against the excludes, then the file against the excludes,
/// the `.fold/` rule, the includes and the default dotfile layer (#52).
///
/// Rows indexed before an exclude was added stay in the index until the
/// next pass prunes them; this keeps them from being served meanwhile.
fn excluded_by_patterns(project: &db::Project, rel_path: &str) -> bool {
    let exclude = project.effective_ignore_patterns();
    let include = project.index_patterns_vec();
    let mut walked = rel_path
        .match_indices('/')
        .map(|(end, _)| &rel_path[..end])
        .chain(std::iter::once(rel_path));
    walked.any(|path| IndexerService::matches_patterns_pub(path, &exclude))
        || rel_path.split('/').next() == Some(".fold")
        || !IndexerService::matches_patterns_pub(rel_path, &include)
        || IndexerService::is_default_dotfile_excluded(rel_path, &include)
}

/// Relative, forward-slashed path of `file` inside `root`, as the indexer
/// computes it when it stores a file (`IndexerService::relative_path`).
fn relative_path(root: &std::path::Path, file: &std::path::Path) -> Option<String> {
    let relative = file.strip_prefix(root).ok()?;
    Some(relative.to_str()?.replace('\\', "/"))
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_shaped_paths_are_plain_relative_paths() {
        for path in ["main.rs", "src/lib.rs", ".env", "a b/c.txt", "café.md"] {
            assert!(is_index_shaped(path), "{path:?} should be index-shaped");
        }
        let too_long = "a".repeat(MAX_PATH_BYTES + 1);
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "src/../x",
            "./x",
            "src/./x",
            "src//x",
            "src/",
            "x\0",
            "src\\x",
            too_long.as_str(),
        ] {
            assert!(!is_index_shaped(path), "{path:?} should be refused");
        }
    }
}
