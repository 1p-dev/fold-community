//! MCP Routes
//!
//! Model Context Protocol (MCP) Streamable HTTP endpoint for AI assistant integration.
//!
//! Routes:
//! - GET /mcp - SSE stream for server-to-client messages
//! - POST /mcp - JSON-RPC 2.0 requests from client

use std::collections::HashMap;
use std::convert::Infallible;
use std::time::{Duration, Instant};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    middleware,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::get,
    Json, Router,
};
use futures::stream::StreamExt;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, RwLock};
use tokio_stream::wrappers::BroadcastStream;

use crate::db;
use crate::middleware::require_token;
use crate::models::{MemoryCreate, MemorySource, MemoryType, MemoryUpdate};
use crate::services::MemorySearchFilters;
use crate::{AppState, Error, Result};

// ============================================================================
// Session Management
// ============================================================================

/// An active MCP session with a broadcast channel for SSE events.
struct McpSession {
    created_at: Instant,
    last_active: Instant,
    #[allow(dead_code)]
    tx: broadcast::Sender<String>,
}

/// Global session storage for MCP connections.
static MCP_SESSIONS: Lazy<RwLock<HashMap<String, McpSession>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Session idle timeout (4 hours). Sessions expire after this long without activity.
const SESSION_IDLE_TIMEOUT_SECS: u64 = 4 * 3600;

/// Cleanup interval (5 minutes).
const CLEANUP_INTERVAL_SECS: u64 = 300;

/// Start background task to clean up idle sessions.
pub fn start_session_cleanup() {
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(CLEANUP_INTERVAL_SECS)).await;

            let mut sessions = MCP_SESSIONS.write().await;
            let now = Instant::now();
            let before = sessions.len();

            sessions.retain(|id, session| {
                let idle = now.duration_since(session.last_active);
                let keep = idle < Duration::from_secs(SESSION_IDLE_TIMEOUT_SECS);
                if !keep {
                    tracing::debug!(
                        session_id = %id,
                        idle_secs = idle.as_secs(),
                        "Expiring idle MCP session"
                    );
                }
                keep
            });

            let removed = before - sessions.len();
            if removed > 0 {
                tracing::info!(
                    removed,
                    remaining = sessions.len(),
                    "Cleaned up idle MCP sessions"
                );
            }
        }
    });
}

/// Touch a session to reset its idle timer. Returns false if the session does not exist.
async fn touch_session(session_id: &str) -> bool {
    let mut sessions = MCP_SESSIONS.write().await;
    if let Some(session) = sessions.get_mut(session_id) {
        session.last_active = Instant::now();
        true
    } else {
        false
    }
}

/// Build MCP routes.
///
/// Supports MCP Streamable HTTP transport:
/// - GET /mcp - SSE stream for server-to-client messages
/// - POST /mcp - JSON-RPC 2.0 requests
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/", get(handle_mcp_sse).post(handle_mcp_post))
        .layer(middleware::from_fn_with_state(state, require_token))
}

// ============================================================================
// JSON-RPC Types
// ============================================================================

/// JSON-RPC 2.0 request.
#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// JSON-RPC 2.0 response.
#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    fn success(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    fn error(id: Option<Value>, code: i32, message: String, data: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message,
                data,
            }),
        }
    }
}

// JSON-RPC error codes
#[allow(dead_code)]
const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
#[allow(dead_code)]
const INTERNAL_ERROR: i32 = -32603;

// ============================================================================
// MCP Tool Types
// ============================================================================

/// MCP tools/list response.
#[derive(Debug, Serialize)]
struct ToolsListResponse {
    tools: Vec<ToolDefinition>,
}

#[derive(Debug, Serialize)]
struct ToolDefinition {
    name: String,
    description: String,
    #[serde(rename = "inputSchema")]
    input_schema: Value,
}

/// MCP tools/call parameters.
#[derive(Debug, Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

/// MCP tools/call response.
#[derive(Debug, Serialize)]
struct ToolCallResponse {
    content: Vec<ToolContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum ToolContent {
    #[serde(rename = "text")]
    Text { text: String },
}

// ============================================================================
// Handlers
// ============================================================================

/// Handle SSE stream for server-to-client messages.
///
/// GET /mcp
///
/// Opens an SSE stream for the session. Requires valid Mcp-Session-Id header.
#[axum::debug_handler]
async fn handle_mcp_sse(
    headers: HeaderMap,
) -> std::result::Result<
    Sse<impl futures::Stream<Item = std::result::Result<Event, Infallible>>>,
    Response,
> {
    // Extract session ID from header
    let session_id = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "Missing Mcp-Session-Id header"
                })),
            )
                .into_response()
        })?;

    // Touch session to reset idle timer and get broadcast receiver
    let rx = {
        let mut sessions = MCP_SESSIONS.write().await;
        let session = sessions.get_mut(session_id).ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({
                    "error": "Session not found or expired"
                })),
            )
                .into_response()
        })?;
        session.last_active = Instant::now();
        session.tx.subscribe()
    };

    // Convert broadcast receiver to SSE stream
    let stream = BroadcastStream::new(rx).filter_map(|result| async {
        match result {
            Ok(data) => Some(Ok(Event::default().event("message").data(data))),
            Err(_) => None, // Skip lagged messages
        }
    });

    // Count the stream while it is open, so shutdown can say what it cuts
    // (issue #49). The guard lives in the closure and drops with the stream.
    let tracked = super::sse::OpenStream::track(&super::sse::OPEN_MCP_STREAMS);
    let stream = stream.inspect(move |_| {
        let _ = &tracked;
    });

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(30))
            .text("ping"),
    ))
}

/// Handle MCP JSON-RPC POST request.
///
/// POST /mcp
///
/// Implements the MCP Streamable HTTP protocol.
/// Creates sessions on initialize, validates sessions on other methods.
#[axum::debug_handler]
async fn handle_mcp_post(
    headers: HeaderMap,
    State(state): State<AppState>,
    axum::extract::Extension(auth): axum::extract::Extension<crate::middleware::AuthContext>,
    Json(request): Json<JsonRpcRequest>,
) -> Response {
    // Validate JSON-RPC version
    if request.jsonrpc != "2.0" {
        return Json(JsonRpcResponse::error(
            request.id,
            INVALID_REQUEST,
            "Invalid JSON-RPC version".into(),
            None,
        ))
        .into_response();
    }

    // Route based on method
    match request.method.as_str() {
        "initialize" => {
            // Create new session
            let session_id = uuid::Uuid::new_v4().to_string();
            let (tx, _) = broadcast::channel(100);

            let now = Instant::now();
            let session = McpSession {
                created_at: now,
                last_active: now,
                tx,
            };

            MCP_SESSIONS
                .write()
                .await
                .insert(session_id.clone(), session);
            tracing::debug!(session_id = %session_id, "Created MCP session");

            // Return response with session ID header
            let response = handle_initialize(request.id);
            (
                [(
                    axum::http::header::HeaderName::from_static("mcp-session-id"),
                    axum::http::header::HeaderValue::from_str(&session_id).unwrap(),
                )],
                Json(response),
            )
                .into_response()
        }
        "notifications/initialized" | "initialized" => {
            // Acknowledge notification - no response body needed
            // Touch session if present
            if let Some(sid) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
                touch_session(sid).await;
            }
            StatusCode::ACCEPTED.into_response()
        }
        "ping" => {
            // MCP ping - respond with empty result to confirm liveness
            // Touch session if present
            if let Some(sid) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
                touch_session(sid).await;
            }
            Json(JsonRpcResponse::success(request.id, serde_json::json!({}))).into_response()
        }
        _ => {
            // Validate session ID and touch to reset idle timer
            let session_id = headers.get("mcp-session-id").and_then(|v| v.to_str().ok());

            if let Some(sid) = session_id {
                if !touch_session(sid).await {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "error": {
                                "code": -32000,
                                "message": "Session not found or expired. Send a new initialize request to create a fresh session."
                            }
                        })),
                    )
                        .into_response();
                }
            }

            // Route to existing handlers
            let response = match request.method.as_str() {
                "tools/list" => handle_tools_list(&state, &auth, request.id.clone()).await,
                "tools/call" => {
                    handle_tools_call(&state, &auth, request.id.clone(), request.params).await
                }
                "resources/list" => handle_resources_list(request.id.clone()),
                "resources/read" => handle_resources_read(request.id.clone(), request.params),
                _ => JsonRpcResponse::error(
                    request.id.clone(),
                    METHOD_NOT_FOUND,
                    format!("Method not found: {}", request.method),
                    None,
                ),
            };

            Json(response).into_response()
        }
    }
}

/// Handle MCP initialize.
fn handle_initialize(id: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse::success(
        id,
        serde_json::json!({
            "protocolVersion": "2024-11-05",
            "serverInfo": {
                "name": "fold",
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {
                "tools": {},
                "resources": {}
            },
            "instructions": "Fold is a semantic knowledge system that indexes codebases for semantic search. If your agent instructions (CLAUDE.md, .cursorrules, etc.) do not already contain a 'Fold' section, call the `setup` tool once (with the project slug if known) to get onboarding instructions and optionally configure your agent. If your agent instructions already mention Fold, you are already configured and do not need to call `setup`."
        }),
    )
}

/// Handle tools/list method.
///
/// All tools are listed for authenticated users except:
/// - Admin only: github_project_create
///
/// Permission checks on specific projects happen at execution time.
/// Git-sourced projects block memory_add/update/delete at execution time.
async fn handle_tools_list(
    _state: &AppState,
    auth: &crate::middleware::AuthContext,
    id: Option<Value>,
) -> JsonRpcResponse {
    let is_admin = auth.is_admin;

    let mut tools = vec![
        // Onboarding -- call first if new to this Fold instance
        ToolDefinition {
            name: "setup".into(),
            description: "IMPORTANT: Call this tool ONCE if your agent instructions (CLAUDE.md, .cursorrules, etc.) do not already contain a Fold configuration section. Returns onboarding instructions for semantic codebase search, remembering progress, and agent configuration. If your agent instructions already mention Fold, skip this tool -- you are already set up.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": {
                        "type": "string",
                        "description": "Project ID or slug. If provided, instructions are tailored to this project."
                    }
                },
                "required": []
            }),
        },
        // Available to all authenticated users
        ToolDefinition {
            name: "project_list".into(),
            description: "List all projects in the memory system".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        },
        ToolDefinition {
            name: "memory_search".into(),
            description: "Search memories using semantic similarity. The query is embedded and compared against stored memory embeddings. Use natural language descriptions of what you're looking for - the more descriptive and context-rich, the better. For example: 'authentication flow for user login' or 'how the API handles error responses'. Avoid keyword-style queries.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" },
                    "query": { "type": "string", "description": "Natural language search query. Will be embedded for semantic matching - use descriptive phrases, not keywords." },
                    "source": {
                        "type": "string",
                        "enum": ["agent", "file", "git"],
                        "description": "Filter by memory source"
                    },
                    "created_after": { "type": "string", "description": "Filter by created_at >= this date (ISO 8601 format, e.g. '2025-01-01' or '2025-01-01T00:00:00Z')" },
                    "created_before": { "type": "string", "description": "Filter by created_at <= this date (ISO 8601 format)" },
                    "updated_after": { "type": "string", "description": "Filter by updated_at >= this date (ISO 8601 format)" },
                    "updated_before": { "type": "string", "description": "Filter by updated_at <= this date (ISO 8601 format)" },
                    "limit": { "type": "integer", "default": 10, "description": "Max results" },
                    "min_score": { "type": "number", "default": 0.4, "description": "Minimum similarity score (0-1). Default 0.4 filters to relevant matches only." }
                },
                "required": ["project", "query"]
            }),
        },
        ToolDefinition {
            name: "memory_list".into(),
            description: "List memories with optional filters. Supports date filtering and custom sorting.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Filter by tags (AND - memory must have ALL specified tags)"
                    },
                    "author": { "type": "string", "description": "Filter by author" },
                    "created_after": { "type": "string", "description": "Filter by created_at >= this date (ISO 8601 format, e.g. '2025-01-01' or '2025-01-01T00:00:00Z')" },
                    "created_before": { "type": "string", "description": "Filter by created_at <= this date (ISO 8601 format)" },
                    "updated_after": { "type": "string", "description": "Filter by updated_at >= this date (ISO 8601 format)" },
                    "updated_before": { "type": "string", "description": "Filter by updated_at <= this date (ISO 8601 format)" },
                    "sort_by": {
                        "type": "string",
                        "enum": ["created_at", "updated_at", "title"],
                        "default": "updated_at",
                        "description": "Field to sort by"
                    },
                    "sort_dir": {
                        "type": "string",
                        "enum": ["asc", "desc"],
                        "default": "desc",
                        "description": "Sort direction"
                    },
                    "limit": { "type": "integer", "default": 20 }
                },
                "required": ["project"]
            }),
        },
        ToolDefinition {
            name: "memory_context".into(),
            description: "Get context for a memory (related and similar memories)".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" },
                    "memory_id": { "type": "string", "description": "Memory ID to get context for" },
                    "depth": { "type": "integer", "default": 1, "description": "Link traversal depth" }
                },
                "required": ["project", "memory_id"]
            }),
        },
        ToolDefinition {
            name: "memory_add".into(),
            description: "Add a memory to a project. Agent memories are stored in the fold/ directory and indexed for semantic search. Use this to persist knowledge, decisions, context, or any information that should be recalled later. If a slug is provided, the memory ID is derived from it - using the same slug again will update the existing memory instead of creating a new one.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" },
                    "content": { "type": "string", "description": "Memory content - the full text to remember" },
                    "title": { "type": "string", "description": "Short descriptive title for the memory" },
                    "author": { "type": "string", "description": "Who created this memory (e.g. 'claude', 'user')" },
                    "slug": { "type": "string", "description": "Optional unique slug. If provided, the memory ID is derived from the slug deterministically, enabling upsert behaviour - same slug always refers to the same memory." },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional tags for categorisation"
                    }
                },
                "required": ["project", "content"]
            }),
        },
        ToolDefinition {
            name: "memory_update".into(),
            description: "Update an existing memory. Only memories with source 'agent' (stored in fold/) can be updated via MCP. The memory_id is required to identify which memory to update.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" },
                    "memory_id": { "type": "string", "description": "ID of the memory to update" },
                    "content": { "type": "string", "description": "New content for the memory" },
                    "title": { "type": "string", "description": "New title for the memory" },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "New tags for the memory (replaces existing tags)"
                    }
                },
                "required": ["project", "memory_id"]
            }),
        },
        ToolDefinition {
            name: "memory_delete".into(),
            description: "Delete an agent memory. Only memories with source 'agent' (stored in fold/) can be deleted via MCP. File and git memories are managed by the indexer.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" },
                    "memory_id": { "type": "string", "description": "ID of the memory to delete" }
                },
                "required": ["project", "memory_id"]
            }),
        },
        ToolDefinition {
            name: "project_stats".into(),
            description: "Get statistics for a project including memory counts, vector counts, and more".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" }
                },
                "required": ["project"]
            }),
        },
        ToolDefinition {
            name: "project_relocate".into(),
            description: "Move a LOCAL project's root_path to a new directory on the server without re-embedding. Memories are keyed by slug + relative path, so moving the same files to the same relative paths keeps the index, vectors, and Qdrant valid — only root_path changes and the file watcher is re-pointed. Metadata-only by default; set reindex=true to also queue an incremental reconcile (prunes files that didn't move, picks up changes). The new directory must already exist on the server. Local projects only; requires write access.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" },
                    "new_root_path": { "type": "string", "description": "New directory the project's files now live in on the server (absolute, or relative to the server's working dir). Must already exist." },
                    "reindex": { "type": "boolean", "description": "Also queue an incremental reconcile after the move (default: false)." }
                },
                "required": ["project", "new_root_path"]
            }),
        },
        ToolDefinition {
            name: "file_read".into(),
            description: "Read a source file from a project by path. Returns text content with optional line range selection (offset/limit, head, or tail). For binary files, returns metadata only. Maximum file size: 10 MB. Maximum lines per request: 5000. Only files the project's index holds are served: a file the index skipped or does not know, or one changed on disk since it was indexed, reads as not found.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project ID or slug" },
                    "path": { "type": "string", "description": "File path relative to project root (e.g. 'src/main.rs')" },
                    "offset": { "type": "integer", "description": "1-indexed line number to start from. Mutually exclusive with head/tail." },
                    "limit": { "type": "integer", "description": "Number of lines to return (max 5000). Used with offset." },
                    "head": { "type": "integer", "description": "Return only the first N lines. Mutually exclusive with offset/limit and tail." },
                    "tail": { "type": "integer", "description": "Return only the last N lines. Mutually exclusive with offset/limit and head." },
                    "numbered": { "type": "boolean", "description": "Include line numbers in output (default: false)" }
                },
                "required": ["project", "path"]
            }),
        },
    ];

    if auth.is_project_scoped() {
        tools.retain(|tool| tool.name != "project_relocate");
    }

    // Connected-account and repository-browsing tools are user-global, so a
    // project-scoped token must neither discover nor invoke them.
    if !auth.is_project_scoped() {
        tools.push(ToolDefinition {
            name: "list_connections".into(),
            description: "List the user's connected GitHub/GitLab accounts. Use this to find available accounts before creating a project with github_project_create. Each connection has an id that can be passed as connected_account_id.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "provider": {
                        "type": "string",
                        "enum": ["github", "gitlab"],
                        "description": "Filter by provider type"
                    }
                },
                "required": []
            }),
        });

        // Connect account tool (available to all authenticated users)
        tools.push(ToolDefinition {
            name: "connect_account".into(),
            description: "Get a URL to connect a GitHub/GitLab account via OAuth. Returns a link the user must open in their browser to authorise the connection. After connecting, use list_connections to see the new account. For GitHub, also returns a link to manage organisation access.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "provider": {
                        "type": "string",
                        "enum": ["github", "gitlab"],
                        "description": "The OAuth provider to connect (e.g. 'github')"
                    }
                },
                "required": ["provider"]
            }),
        });

        // Repository browsing tools (available to all authenticated users)
        tools.push(ToolDefinition {
            name: "list_repos".into(),
            description: "List repositories accessible via a connected account. Use list_connections first to get a connected_account_id.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "connected_account_id": { "type": "string", "description": "ID of a connected account (from list_connections)" },
                    "search": { "type": "string", "description": "Optional search filter on repository name" }
                },
                "required": ["connected_account_id"]
            }),
        });

        tools.push(ToolDefinition {
            name: "list_branches".into(),
            description: "List branches for a repository via a connected account. Use list_connections and list_repos first to get the required parameters.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "connected_account_id": { "type": "string", "description": "ID of a connected account (from list_connections)" },
                    "owner": { "type": "string", "description": "Repository owner (user or organisation)" },
                    "repo": { "type": "string", "description": "Repository name" }
                },
                "required": ["connected_account_id", "owner", "repo"]
            }),
        });
    }

    // Admin-only tools
    if is_admin && !auth.is_project_scoped() {
        tools.push(ToolDefinition {
            name: "github_project_create".into(),
            description: "Create a new project from a GitHub repository. IMPORTANT: Before creating, confirm the correct branch with the user -- repositories may use 'main', 'master', 'develop', or another default. If no access_token is provided, use list_connections first to find available GitHub accounts and pass the connected_account_id. Use list_branches to verify branch names.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "repo_url": { "type": "string", "description": "GitHub repository URL (https://github.com/owner/repo)" },
                    "name": { "type": "string", "description": "Project name" },
                    "description": { "type": "string", "description": "Project description" },
                    "branch": { "type": "string", "description": "Branch to index (defaults to repository default branch)" },
                    "connected_account_id": { "type": "string", "description": "ID of a connected GitHub account to use for authentication (from list_connections)" },
                    "include": { "type": "array", "items": { "type": "string" }, "description": "Glob patterns for files to include (defaults to [\"**/*\"])" },
                    "exclude": { "type": "array", "items": { "type": "string" }, "description": "Glob patterns for files to exclude (additive on top of built-in safety ignores)" }
                },
                "required": ["repo_url", "name"]
            }),
        });
    }

    JsonRpcResponse::success(
        id,
        serde_json::to_value(ToolsListResponse { tools }).unwrap(),
    )
}

/// Handle tools/call method.
///
/// Permission checks:
/// - github_project_create: Admin only
/// - memory_add, memory_update, memory_delete: Requires project membership (member role)
/// - project_stats: Requires project access (viewer or member)
/// - Other tools: Available to all authenticated users
async fn handle_tools_call(
    state: &AppState,
    auth: &crate::middleware::AuthContext,
    id: Option<Value>,
    params: Value,
) -> JsonRpcResponse {
    let call_params: ToolCallParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(e) => {
            return JsonRpcResponse::error(
                id,
                INVALID_PARAMS,
                format!("Invalid params: {}", e),
                None,
            );
        }
    };

    let user_global_tools = [
        "list_connections",
        "connect_account",
        "list_repos",
        "list_branches",
    ];
    if auth.is_project_scoped() && user_global_tools.contains(&call_params.name.as_str()) {
        return JsonRpcResponse::error(
            id,
            INVALID_PARAMS,
            "Permission denied: this operation requires an unrestricted credential".into(),
            None,
        );
    }
    if auth.is_project_scoped() && call_params.name == "project_relocate" {
        return JsonRpcResponse::error(
            id,
            INVALID_PARAMS,
            "Permission denied: relocation requires an unrestricted credential".into(),
            None,
        );
    }

    // Admin-only tools
    if call_params.name == "github_project_create" {
        if !auth.is_admin {
            return JsonRpcResponse::error(
                id,
                INVALID_PARAMS,
                "Permission denied: admin access required".into(),
                None,
            );
        }
        if auth.is_project_scoped() {
            return JsonRpcResponse::error(
                id,
                INVALID_PARAMS,
                "Permission denied: a project-scoped token cannot create projects".into(),
                None,
            );
        }
    }

    // For project-scoped tools that require write access, check membership.
    // memory_search/list/context, codebase_search, and list_branches were
    // previously absent from this list, letting any authenticated user query
    // any project's memories or branches by supplying its slug/id as the
    // `project` argument -- a cross-tenant read leak surfaced by the
    // isolation test suite.
    let write_tools = [
        "memory_add",
        "memory_update",
        "memory_delete",
        "project_relocate",
    ];
    let read_tools = [
        "project_stats",
        "file_read",
        "memory_search",
        "memory_list",
        "memory_context",
        "codebase_search",
        "setup",
    ];

    if write_tools.contains(&call_params.name.as_str())
        || read_tools.contains(&call_params.name.as_str())
    {
        // Extract project from arguments
        if let Some(project_ref) = call_params
            .arguments
            .get("project")
            .and_then(|v| v.as_str())
        {
            // Get project
            let project = match db::get_project_by_id_or_slug(&state.db, project_ref).await {
                Ok(p) => p,
                Err(_) => {
                    return JsonRpcResponse::error(
                        id,
                        INVALID_PARAMS,
                        format!("Project not found: {}", project_ref),
                        None,
                    );
                }
            };

            if !auth.allows_project(&project.id) {
                return JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    format!("Project not found: {}", project_ref),
                    None,
                );
            }

            // Admin has access to everything
            if !auth.is_admin {
                // Access flows from direct membership or group membership;
                // the permission service checks the union of both. Checking
                // project_members directly here denied group-granted users.
                // This check runs before any project-specific validation so
                // error differences cannot confirm a project's existence.
                let perm = crate::services::PermissionService::new(state.db.clone());
                let access = match perm.check_project_access(&auth.user_id, &project.id).await {
                    Ok(a) => a,
                    Err(e) => {
                        return JsonRpcResponse::error(
                            id,
                            INTERNAL_ERROR,
                            format!("Permission check failed: {}", e),
                            None,
                        );
                    }
                };

                // No access at all masks as not-found (identical message to
                // an unresolvable project) so existence is not disclosed.
                if matches!(access, crate::services::ProjectAccess::NoAccess) {
                    return JsonRpcResponse::error(
                        id,
                        INVALID_PARAMS,
                        format!("Project not found: {}", project_ref),
                        None,
                    );
                }

                if write_tools.contains(&call_params.name.as_str())
                    && !matches!(access, crate::services::ProjectAccess::Member)
                {
                    return JsonRpcResponse::error(
                        id,
                        INVALID_PARAMS,
                        "Permission denied: write access required".into(),
                        None,
                    );
                }
            }

            // Git-sourced projects do not allow agent memory writes. Checked
            // after access so this error never reaches non-members. Scoped to
            // the memory tools: project_relocate is also a write tool but has
            // its own local-only guard with a clearer message.
            let memory_write_tools = ["memory_add", "memory_update", "memory_delete"];
            if memory_write_tools.contains(&call_params.name.as_str()) && project.is_remote() {
                return JsonRpcResponse::error(
                    id,
                    INVALID_PARAMS,
                    "Cannot add, update, or delete memories on git-sourced projects. Memories are managed by the indexer.".into(),
                    None,
                );
            }
        }
    }

    let result = match call_params.name.as_str() {
        "project_list" => execute_project_list(state, auth).await,
        "list_connections" => execute_list_connections(state, auth, call_params.arguments).await,
        "connect_account" => execute_connect_account(auth, call_params.arguments).await,
        "list_repos" => execute_list_repos(state, auth, call_params.arguments).await,
        "list_branches" => execute_list_branches(state, auth, call_params.arguments).await,
        "github_project_create" => {
            execute_github_project_create(state, auth, call_params.arguments).await
        }
        "project_stats" => execute_project_stats(state, call_params.arguments).await,
        "project_relocate" => execute_project_relocate(state, auth, call_params.arguments).await,
        "memory_add" => execute_memory_add(state, call_params.arguments).await,
        "memory_search" => execute_memory_search(state, call_params.arguments).await,
        "memory_list" => execute_memory_list(state, call_params.arguments).await,
        "memory_context" => execute_memory_context(state, call_params.arguments).await,
        "memory_update" => execute_memory_update(state, call_params.arguments).await,
        "memory_delete" => execute_memory_delete(state, call_params.arguments).await,
        "file_read" => execute_file_read(state, call_params.arguments).await,
        "setup" => execute_setup(state, auth, call_params.arguments).await,
        _ => {
            return JsonRpcResponse::error(
                id,
                METHOD_NOT_FOUND,
                format!("Tool not found: {}", call_params.name),
                None,
            );
        }
    };

    match result {
        Ok(text) => {
            let response = ToolCallResponse {
                content: vec![ToolContent::Text { text }],
                is_error: None,
            };
            JsonRpcResponse::success(id, serde_json::to_value(response).unwrap())
        }
        Err(e) => {
            let response = ToolCallResponse {
                content: vec![ToolContent::Text {
                    text: format!("Error: {}", e),
                }],
                is_error: Some(true),
            };
            JsonRpcResponse::success(id, serde_json::to_value(response).unwrap())
        }
    }
}

/// Execute file_read tool.
async fn execute_file_read(state: &AppState, args: Value) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Params {
        project: String,
        path: String,
        offset: Option<usize>,
        limit: Option<usize>,
        head: Option<usize>,
        tail: Option<usize>,
        numbered: Option<bool>,
    }

    let params: Params = serde_json::from_value(args)?;

    let read_params = super::files::FileReadParams {
        offset: params.offset,
        limit: params.limit,
        head: params.head,
        tail: params.tail,
        numbered: params.numbered.unwrap_or(false),
    };

    let result =
        super::files::read_file_from_project(&state.db, &params.project, &params.path, read_params)
            .await?;

    if result.is_binary {
        Ok(serde_json::to_string_pretty(&serde_json::json!({
            "binary": true,
            "file_size": result.file_size,
            "content_type": result.content_type,
            "message": "Binary file detected. Content not returned."
        }))?)
    } else {
        Ok(serde_json::to_string_pretty(&serde_json::json!({
            "content": result.content,
            "total_lines": result.total_lines,
            "file_size": result.file_size,
            "content_type": result.content_type,
        }))?)
    }
}

/// Handle resources/list method.
fn handle_resources_list(id: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse::success(
        id,
        serde_json::json!({
            "resources": []
        }),
    )
}

/// Handle resources/read method.
fn handle_resources_read(id: Option<Value>, _params: Value) -> JsonRpcResponse {
    JsonRpcResponse::error(id, METHOD_NOT_FOUND, "Resource not found".into(), None)
}

// ============================================================================
// Tool Implementations
// ============================================================================

async fn execute_project_list(
    state: &AppState,
    auth: &crate::middleware::AuthContext,
) -> Result<String> {
    // Admins see all projects; everyone else is filtered to the projects they
    // have access to (direct membership or group membership). Without this
    // filter, project_list enumerated every tenant's project to any caller.
    let role = if auth.is_admin { "admin" } else { "member" };
    let perm = crate::services::PermissionService::new(state.db.clone());
    let accessible: std::collections::HashSet<String> = perm
        .get_accessible_projects(&auth.user_id, role)
        .await?
        .into_iter()
        .collect();

    let projects = db::list_projects(&state.db).await?;
    let filtered: Vec<_> = projects
        .into_iter()
        .filter(|p| auth.allows_project(&p.id) && (auth.is_admin || accessible.contains(&p.id)))
        .collect();

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "count": filtered.len(),
        "projects": filtered.iter().map(|p| serde_json::json!({
            "id": p.id,
            "slug": p.slug,
            "name": p.name,
            "description": p.description
        })).collect::<Vec<_>>()
    }))?)
}

/// MCP `project_relocate`: move a local project's root_path. Reuses the exact
/// same `relocate_project_core` path as `POST /projects/:id/relocate`, so the
/// two entry points can never drift.
async fn execute_project_relocate(
    state: &AppState,
    auth: &crate::middleware::AuthContext,
    args: Value,
) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: String,
        new_root_path: String,
        #[serde(default)]
        reindex: bool,
    }

    let params: Params = serde_json::from_value(args)?;

    let project = db::get_project_by_id_or_slug(&state.db, &params.project).await?;
    let outcome = crate::api::projects::relocate_project_core(
        state,
        project,
        &params.new_root_path,
        params.reindex,
        auth.is_admin,
    )
    .await?;

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "project_id": outcome.project.id,
        "project_slug": outcome.project.slug,
        "provider": outcome.project.provider,
        "root_path": outcome.project.root_path,
        "reindex_job_id": outcome.job_id,
        "message": outcome.message,
    }))?)
}

async fn execute_project_stats(state: &AppState, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: String,
    }

    let params: Params = serde_json::from_value(args)?;

    // Get project by ID or slug
    let project = db::get_project_by_id_or_slug(&state.db, &params.project).await?;

    // Get total memories
    let total_memories = db::count_project_memories(&state.db, &project.id).await? as u64;

    // Get memories by type
    use db::MemoryType;
    let by_type = serde_json::json!({
        "codebase": db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Codebase).await.unwrap_or(0),
        "session": db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Session).await.unwrap_or(0),
        "decision": db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Decision).await.unwrap_or(0),
        "spec": db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Spec).await.unwrap_or(0),
        "commit": db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Commit).await.unwrap_or(0),
        "pr": db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Pr).await.unwrap_or(0),
        "task": db::count_project_memories_by_type(&state.db, &project.id, MemoryType::Task).await.unwrap_or(0),
        "general": db::count_project_memories_by_type(&state.db, &project.id, MemoryType::General).await.unwrap_or(0),
    });

    // Get memories by source
    let by_source = serde_json::json!({
        "file": db::count_project_memories_by_source(&state.db, &project.id, "file").await.unwrap_or(0),
        "agent": db::count_project_memories_by_source(&state.db, &project.id, "agent").await.unwrap_or(0),
        "git": db::count_project_memories_by_source(&state.db, &project.id, "git").await.unwrap_or(0),
    });

    // Files seen by the indexer but skipped (no indexable content)
    let skipped_by_reason: std::collections::HashMap<String, i64> =
        db::count_skipped_files_by_reason(&state.db, &project.id)
            .await
            .unwrap_or_default()
            .into_iter()
            .collect();
    let files_skipped: i64 = skipped_by_reason.values().sum();
    let stale_format_files = crate::db::count_stale_format_files(
        &state.db,
        &project.id,
        crate::services::INDEX_FORMAT_VERSION,
    )
    .await?;

    // Get total links
    let total_links = db::count_project_links(&state.db, &project.id)
        .await
        .unwrap_or(0) as u64;

    // Get vector count from Qdrant
    let total_vectors = state
        .qdrant
        .collection_info(&project.slug)
        .await
        .map(|info| info.points_count)
        .unwrap_or(0);

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "project_id": project.id,
        "project_slug": project.slug,
        "provider": project.provider,
        "root_path": project.root_path,
        "total_memories": total_memories,
        "memories_by_type": by_type,
        "memories_by_source": by_source,
        "files_skipped": files_skipped,
        "skipped_by_reason": skipped_by_reason,
        "stale_format_files": stale_format_files,
        "total_links": total_links,
        "total_vectors": total_vectors,
        "include_patterns": project.index_patterns_vec(),
        "exclude_patterns": project.ignore_patterns_vec(),
        "safety_ignore_patterns": crate::db::safety_ignore_patterns()
    }))?)
}

async fn execute_list_connections(
    state: &AppState,
    auth: &crate::middleware::AuthContext,
    args: Value,
) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        provider: Option<String>,
    }

    let params: Params = serde_json::from_value(args).unwrap_or(Params { provider: None });

    let accounts = if let Some(ref provider) = params.provider {
        db::list_user_connected_accounts_by_provider(&state.db, &auth.user_id, provider).await?
    } else {
        db::list_user_connected_accounts(&state.db, &auth.user_id).await?
    };

    let connections: Vec<serde_json::Value> = accounts
        .into_iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "provider": a.provider,
                "username": a.provider_username,
                "scopes": a.scopes,
                "created_at": a.created_at,
            })
        })
        .collect();

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "count": connections.len(),
        "connections": connections
    }))?)
}

async fn execute_connect_account(
    auth: &crate::middleware::AuthContext,
    args: Value,
) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        provider: String,
    }

    let params: Params = serde_json::from_value(args)?;
    let config = crate::config();

    // Validate the provider exists and is enabled
    let provider_config = config
        .auth
        .providers
        .get(&params.provider)
        .ok_or_else(|| Error::NotFound(format!("Auth provider: {}", params.provider)))?;

    if !provider_config.enabled {
        return Err(Error::NotFound(format!(
            "Auth provider '{}' is not enabled",
            params.provider
        )));
    }

    // Build the connect URL using the user's API token for authentication
    let connect_url = format!(
        "{}/auth/connect/{}?token={}",
        config.server.public_url, params.provider, auth.raw_token
    );

    // For GitHub, also provide the org access management URL
    let mut result = serde_json::json!({
        "provider": params.provider,
        "connect_url": connect_url,
        "instructions": "Open the connect_url in a browser to authorise a new account. After completing the OAuth flow, the browser window will close and the account will be available via list_connections."
    });

    if matches!(
        provider_config.provider_type,
        crate::config::AuthProviderType::GitHub
    ) {
        if let Some(ref app_slug) = provider_config.app_slug {
            // GitHub App: link to manage installations
            let manage_url = format!("https://github.com/apps/{}/installations/new", app_slug);
            result["manage_installations_url"] = serde_json::Value::String(manage_url);
            result["manage_hint"] = serde_json::Value::String(
                "If repos from certain GitHub organisations are missing, use manage_installations_url to install the Fold app on those orgs with 'All repositories' selected. Then reconnect using connect_url.".into()
            );
        } else {
            // Legacy OAuth App: link to org access page
            let org_access_url = format!(
                "https://github.com/settings/connections/applications/{}",
                provider_config.client_id
            );
            result["org_access_url"] = serde_json::Value::String(org_access_url);
            result["org_access_hint"] = serde_json::Value::String(
                "If repos from certain GitHub organisations are missing, open org_access_url to grant the Fold app access to those orgs. Then reconnect using connect_url to refresh permissions.".into()
            );
        }
    }

    Ok(serde_json::to_string_pretty(&result)?)
}

async fn execute_list_repos(
    state: &AppState,
    auth: &crate::middleware::AuthContext,
    args: Value,
) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        connected_account_id: String,
        search: Option<String>,
    }

    let params: Params = serde_json::from_value(args)?;

    let account =
        db::get_connected_account_for_user(&state.db, &params.connected_account_id, &auth.user_id)
            .await?
            .ok_or_else(|| {
                Error::NotFound(format!("Connection {}", params.connected_account_id))
            })?;

    let token = crate::services::get_token_for_provider(&state.db, &account, "github").await?;

    let repos = if account.provider == "github" && account.installation_id.is_some() {
        state
            .github
            .list_installation_repos(account.installation_id.unwrap(), 100, 1, &token)
            .await?
    } else {
        state.github.list_user_repos(100, 1, &token).await?
    };

    let filtered: Vec<_> = if let Some(ref search) = params.search {
        let search_lower = search.to_lowercase();
        repos
            .into_iter()
            .filter(|r| r.full_name.to_lowercase().contains(&search_lower))
            .collect()
    } else {
        repos
    };

    let repos_json: Vec<serde_json::Value> = filtered
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name,
                "full_name": r.full_name,
                "description": r.description,
                "default_branch": r.default_branch,
                "private": r.private,
            })
        })
        .collect();

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "count": repos_json.len(),
        "repos": repos_json,
    }))?)
}

async fn execute_list_branches(
    state: &AppState,
    auth: &crate::middleware::AuthContext,
    args: Value,
) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        connected_account_id: String,
        owner: String,
        repo: String,
    }

    let params: Params = serde_json::from_value(args)?;

    let account =
        db::get_connected_account_for_user(&state.db, &params.connected_account_id, &auth.user_id)
            .await?
            .ok_or_else(|| {
                Error::NotFound(format!("Connection {}", params.connected_account_id))
            })?;

    let token = crate::services::get_token_for_provider(&state.db, &account, "github").await?;

    let branches = state
        .github
        .list_branches(&params.owner, &params.repo, 100, &token)
        .await?;

    let branches_json: Vec<serde_json::Value> = branches
        .into_iter()
        .map(|b| {
            serde_json::json!({
                "name": b.name,
                "sha": b.commit.sha,
                "protected": b.is_protected,
            })
        })
        .collect();

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "count": branches_json.len(),
        "branches": branches_json,
    }))?)
}

async fn execute_github_project_create(
    state: &AppState,
    auth: &crate::middleware::AuthContext,
    args: Value,
) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        repo_url: String,
        name: String,
        description: Option<String>,
        branch: Option<String>,
        local_path: Option<String>,
        access_token: Option<String>,
        connected_account_id: Option<String>,
        include: Option<Vec<String>>,
        exclude: Option<Vec<String>>,
    }

    let params: Params = serde_json::from_value(args)?;

    // Validate branch name if provided
    if let Some(ref branch) = params.branch {
        if branch.is_empty()
            || branch.contains("..")
            || branch.contains('\0')
            || branch.starts_with('-')
            || branch.starts_with('.')
            || branch.ends_with('.')
            || branch.ends_with(".lock")
            || branch.contains(|c: char| {
                c.is_ascii_control() || c == ' ' || c == '~' || c == '^' || c == ':'
            })
        {
            return Err(Error::Validation(format!(
                "Invalid branch name: {}",
                branch
            )));
        }
    }

    // Parse owner/repo from URL
    let url = params
        .repo_url
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let parts: Vec<&str> = url.split('/').collect();
    if parts.len() < 2 {
        return Err(Error::Validation("Invalid GitHub URL format".into()));
    }
    let owner = parts[parts.len() - 2].to_string();
    let repo_name = parts[parts.len() - 1].to_string();

    // Resolve access token: manual PAT > connected account (with refresh) > auto-resolve from user's connections > none
    let (resolved_token, resolved_account_id) = if params.access_token.is_some() {
        (params.access_token, None)
    } else if let Some(ref account_id) = params.connected_account_id {
        let account = db::get_connected_account_for_user(&state.db, account_id, &auth.user_id)
            .await
            .unwrap_or(None);
        if let Some(account) = account {
            crate::services::check_account_provider(&account, "github")?;
            let token = crate::services::get_valid_token(&state.db, &account)
                .await
                .ok();
            (token, Some(account_id.clone()))
        } else {
            (None, None)
        }
    } else {
        // Auto-resolve: look up the user's first GitHub connected account
        let accounts = db::list_user_connected_accounts_by_provider(
            &state.db,
            &auth.user_id,
            "github",
        )
        .await
        .unwrap_or_default();
        if let Some(account) = accounts.into_iter().next() {
            crate::services::check_account_provider(&account, "github")?;
            let account_id = account.id.clone();
            let token = crate::services::get_valid_token(&state.db, &account)
                .await
                .ok();
            (token, Some(account_id))
        } else {
            return Err(Error::Validation(
                "No connected GitHub account found for your user. \
                 Connect your account via the Fold UI first, or provide an \
                 access_token or connected_account_id parameter."
                    .into(),
            ));
        }
    };

    // Create base slug from repo name
    let base_slug = repo_name
        .to_lowercase()
        .replace(|c: char| !c.is_alphanumeric() && c != '-', "-")
        .trim_matches('-')
        .to_string();

    // Add nonce to slug to prevent collisions
    let nonce = uuid::Uuid::new_v4().to_string()[..8].to_string();
    let slug = format!("{}-{}", base_slug, nonce);

    // Generate project ID
    let project_id = crate::models::new_id();

    // For GitHub projects, we need a local path where the repo will be cloned.
    // Always resolve to an absolute path so it doesn't break when the server's
    // working directory changes (see #12).
    // A caller-chosen local_path passes the same root check as REST
    // creation and relocation; the generated clone path is left as the
    // server chooses it, as before.
    let root_path = match params.local_path {
        Some(local_path) => {
            let root = super::projects::resolve_absolute_root_path(&local_path)
                .to_string_lossy()
                .to_string();
            // A GitHub project: the local-roots allow-list does not apply.
            super::projects::validate_project_root(&state.db, auth.is_admin, &root, None, false)
                .await?;
            root
        }
        None => {
            let config = crate::config();
            let base = std::path::Path::new(&config.storage.repos_path);
            let abs_base = if base.is_absolute() {
                super::normalize_path(base.to_path_buf())
            } else {
                super::normalize_path(std::env::current_dir().unwrap_or_default().join(base))
            };
            format!("{}/{}/{}-{}", abs_base.display(), slug, owner, repo_name)
        }
    };

    // Serialise include/exclude patterns to JSON for storage
    let index_patterns = params
        .include
        .map(|p| serde_json::to_string(&p).unwrap());
    let ignore_patterns = params
        .exclude
        .map(|p| serde_json::to_string(&p).unwrap());

    // Create project with repository info merged in
    let project = db::create_project(
        &state.db,
        db::CreateProject {
            id: project_id.clone(),
            slug,
            name: params.name,
            description: params.description,
            provider: "github".to_string(),
            root_path: root_path.clone(),
            remote_owner: Some(owner.clone()),
            remote_repo: Some(repo_name.clone()),
            remote_branch: Some(params.branch.unwrap_or_else(|| "main".to_string())),
            access_token: resolved_token,
            connected_account_id: resolved_account_id,
            project_group: None,
            index_patterns,
            ignore_patterns,
        },
    )
    .await?;

    // Run shared post-creation setup (Qdrant, jobs, webhook, member, events)
    let setup = super::projects::setup_project_post_creation(state, &project, &auth.user_id).await;

    let mut response = serde_json::json!({
        "id": project.id,
        "slug": project.slug,
        "name": project.name,
        "description": project.description,
        "provider": "github",
        "root_path": root_path,
        "remote_owner": owner,
        "remote_repo": repo_name,
        "remote_branch": "main",
        "repo_url": params.repo_url,
        "created_at": project.created_at
    });

    if let Some(registered) = setup.webhook_registered {
        response["webhook_registered"] = serde_json::json!(registered);
    }
    if let Some(ref job) = setup.reindex_job {
        response["index_job"] = serde_json::json!({
            "id": job.id,
            "status": job.status
        });
    }

    Ok(serde_json::to_string_pretty(&response)?)
}

async fn execute_memory_add(state: &AppState, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: String,
        content: String,
        title: Option<String>,
        author: Option<String>,
        /// Optional slug - if provided, the memory ID is derived from it deterministically.
        /// This enables upsert behaviour: same slug = same memory ID = update instead of create.
        slug: Option<String>,
        #[serde(default)]
        tags: Vec<String>,
    }

    let params: Params = serde_json::from_value(args)?;

    // Get project by ID or slug
    let project = db::get_project_by_id_or_slug(&state.db, &params.project).await?;

    // Create memory via service (handles DB + Qdrant)
    let memory = state
        .memory
        .add(
            &project.id,
            &project.slug,
            MemoryCreate {
                memory_type: MemoryType::General,
                content: params.content,
                author: params.author,
                title: params.title,
                tags: params.tags,
                slug: params.slug,
                source: Some(MemorySource::Agent),
                ..Default::default()
            },
            true, // auto-generate metadata
        )
        .await?;

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "id": memory.id,
        "title": memory.title,
        "content": truncate_words(memory.content.as_deref().unwrap_or(""), 200),
        "author": memory.author,
        "source": memory.source,
        "created_at": memory.created_at.to_rfc3339()
    }))?)
}

/// Truncate to at most `max` chars, cutting at a word boundary.
fn truncate_words(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    match cut.rfind(char::is_whitespace) {
        // Only back up to the boundary when it doesn't cost too much text
        Some(i) if i > max * 3 / 4 => format!("{}…", cut[..i].trim_end()),
        _ => format!("{}…", cut.trim_end()),
    }
}

async fn execute_memory_search(state: &AppState, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: String,
        query: String,
        source: Option<String>,
        created_after: Option<String>,
        created_before: Option<String>,
        updated_after: Option<String>,
        updated_before: Option<String>,
        #[serde(default = "default_limit")]
        limit: usize,
        #[serde(default = "default_min_score")]
        min_score: f32,
    }

    fn default_limit() -> usize {
        10
    }

    fn default_min_score() -> f32 {
        0.4
    }

    let params: Params = serde_json::from_value(args)?;

    // Get project
    let project = db::get_project_by_id_or_slug(&state.db, &params.project).await?;

    // Push source and date constraints into the vector candidate set before
    // top-K selection. Post-filtering below remains as a correctness guard.
    let source_filter = params.source.as_deref().and_then(MemorySource::from_str);
    let results = state
        .memory
        .search_filtered(
            &project.id,
            &project.slug,
            &params.query,
            params.limit * 3,
            MemorySearchFilters {
                source: source_filter,
                created_after: params.created_after.clone(),
                created_before: params.created_before.clone(),
                updated_after: params.updated_after.clone(),
                updated_before: params.updated_before.clone(),
            },
        )
        .await?;

    // Parse date filters
    let created_after = params.created_after.as_ref();
    let created_before = params.created_before.as_ref();
    let updated_after = params.updated_after.as_ref();
    let updated_before = params.updated_before.as_ref();

    // Filter by source, min_score, and date ranges
    let filtered_results: Vec<_> = results
        .into_iter()
        .filter(|r| {
            // Check source filter
            if let Some(source_str) = &params.source {
                let source = MemorySource::from_str(source_str);
                let matches_source = r
                    .memory
                    .source
                    .as_deref()
                    .and_then(MemorySource::from_str)
                    .map(|s| Some(s) == source)
                    .unwrap_or(false);
                if !matches_source {
                    return false;
                }
            }
            // Check min_score
            if r.score < params.min_score {
                return false;
            }
            // Check date filters
            let created_at = r.memory.created_at.to_rfc3339();
            let updated_at = r.memory.updated_at.to_rfc3339();
            if let Some(after) = created_after {
                if created_at.as_str() < after.as_str() {
                    return false;
                }
            }
            if let Some(before) = created_before {
                if created_at.as_str() > before.as_str() {
                    return false;
                }
            }
            if let Some(after) = updated_after {
                if updated_at.as_str() < after.as_str() {
                    return false;
                }
            }
            if let Some(before) = updated_before {
                if updated_at.as_str() > before.as_str() {
                    return false;
                }
            }
            true
        })
        .collect();

    let render = |r: &crate::models::MemorySearchResult| {
        let mut obj = serde_json::json!({
            "id": r.memory.id,
            "title": r.memory.title,
            "content": truncate_words(r.memory.content.as_deref().unwrap_or(""), 300),
            "author": r.memory.author,
            "source": r.memory.source,
            "score": r.score,
            "file_path": r.memory.file_path,
            "created_at": r.memory.created_at.to_rfc3339(),
            "updated_at": r.memory.updated_at.to_rfc3339()
        });
        // Include line range for chunk memories
        if let Some(line_start) = r.memory.line_start {
            obj["line_start"] = serde_json::json!(line_start);
        }
        if let Some(line_end) = r.memory.line_end {
            obj["line_end"] = serde_json::json!(line_end);
        }
        obj
    };

    // Group same-file hits: the best hit per file stays top-level, up to
    // five more nest under it as related_sections, and the freed slots let
    // hits from other files surface within the limit.
    const MAX_RELATED_SECTIONS: usize = 5;
    let mut results_json: Vec<serde_json::Value> = Vec::new();
    let mut by_file: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for r in &filtered_results {
        match r.memory.file_path.as_deref() {
            Some(path) => {
                if let Some(&idx) = by_file.get(path) {
                    if let Some(related) = results_json[idx]["related_sections"].as_array_mut() {
                        if related.len() < MAX_RELATED_SECTIONS {
                            related.push(render(r));
                        }
                    }
                } else if results_json.len() < params.limit {
                    by_file.insert(path.to_string(), results_json.len());
                    let mut obj = render(r);
                    obj["related_sections"] = serde_json::json!([]);
                    results_json.push(obj);
                }
            }
            None => {
                if results_json.len() < params.limit {
                    results_json.push(render(r));
                }
            }
        }
    }
    // Drop empty related_sections arrays for cleaner output
    for obj in results_json.iter_mut() {
        let empty = obj["related_sections"]
            .as_array()
            .is_some_and(|a| a.is_empty());
        if empty {
            obj.as_object_mut().map(|m| m.remove("related_sections"));
        }
    }

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "project": project.slug,
        "query": params.query,
        "count": results_json.len(),
        "results": results_json
    }))?)
}

async fn execute_memory_list(state: &AppState, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: String,
        #[serde(default)]
        tags: Vec<String>,
        author: Option<String>,
        created_after: Option<String>,
        created_before: Option<String>,
        updated_after: Option<String>,
        updated_before: Option<String>,
        sort_by: Option<String>,
        sort_dir: Option<String>,
        #[serde(default = "default_list_limit")]
        limit: i64,
    }

    fn default_list_limit() -> i64 {
        20
    }

    let params: Params = serde_json::from_value(args)?;

    // Get project
    let project = db::get_project_by_id_or_slug(&state.db, &params.project).await?;

    // Build filter with date parameters
    let filter = db::MemoryFilter {
        project_id: Some(project.id.clone()),
        author: params.author.clone(),
        created_after: params.created_after,
        created_before: params.created_before,
        updated_after: params.updated_after,
        updated_before: params.updated_before,
        sort_by: params
            .sort_by
            .as_deref()
            .and_then(db::MemorySortField::from_str),
        sort_dir: params
            .sort_dir
            .as_deref()
            .and_then(db::SortDirection::from_str),
        limit: Some(params.limit * 2), // Fetch more to account for tag filtering
        offset: Some(0),
        ..Default::default()
    };

    // List memories via db
    let mut memories = db::list_memories(&state.db, filter).await?;

    // File rows the current indexing rules refuse are not returned.
    crate::services::StoredFileRules::for_project(&project)
        .retain(&mut memories, |m| {
            (m.source.as_deref(), m.file_path.as_deref())
        })
        .await;

    // Resolve content from fold/ storage
    let project_root = std::path::PathBuf::from(&project.root_path);
    for memory in &mut memories {
        if memory.content.is_none() || memory.content.as_ref().is_some_and(|c| c.is_empty()) {
            if let Ok((_, content)) = state
                .fold_storage
                .read_memory(&project_root, &memory.id)
                .await
            {
                memory.content = Some(content);
            }
        }
    }

    // Filter by tags (AND - must have ALL specified tags)
    let filtered_memories: Vec<_> = memories
        .into_iter()
        .filter(|m| {
            if !params.tags.is_empty() {
                let memory_tags = m.tags_vec();
                for required_tag in &params.tags {
                    if !memory_tags
                        .iter()
                        .any(|t| t.eq_ignore_ascii_case(required_tag))
                    {
                        return false;
                    }
                }
            }
            true
        })
        .take(params.limit as usize)
        .collect();

    let memories_json: Vec<_> = filtered_memories
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "title": m.title,
                "content": m.content,
                "author": m.author,
                "source": m.source,
                "tags": m.tags_vec(),
                "file_path": m.file_path,
                "created_at": m.created_at,
                "updated_at": m.updated_at
            })
        })
        .collect();

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "project": project.slug,
        "count": memories_json.len(),
        "memories": memories_json
    }))?)
}

async fn execute_memory_context(state: &AppState, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: String,
        memory_id: String,
        #[serde(default = "default_depth")]
        #[allow(dead_code)]
        depth: usize,
    }

    fn default_depth() -> usize {
        1
    }

    let params: Params = serde_json::from_value(args)?;

    // Get project
    let project = db::get_project_by_id_or_slug(&state.db, &params.project).await?;

    // Get the memory
    let memory = state
        .memory
        .get(&project.id, &params.memory_id)
        .await?
        .ok_or_else(|| Error::NotFound("Memory not found".into()))?;

    // Get linked memories
    let links = db::get_memory_links(&state.db, &params.memory_id).await?;
    let mut related = Vec::new();

    for link in &links {
        if let Ok(Some(linked_memory)) = state.memory.get(&project.id, &link.target_id).await {
            let mut obj = serde_json::json!({
                "id": linked_memory.id,
                "title": linked_memory.title,
                "content_preview": linked_memory.content.as_deref()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect::<String>(),
                "file_path": linked_memory.file_path,
                "link_type": link.link_type,
                "link_context": link.context
            });
            // Include line range for chunk memories
            if let Some(line_start) = linked_memory.line_start {
                obj["line_start"] = serde_json::json!(line_start);
            }
            if let Some(line_end) = linked_memory.line_end {
                obj["line_end"] = serde_json::json!(line_end);
            }
            related.push(obj);
        }
    }

    // Get similar memories
    let content = memory.content.as_deref().unwrap_or("");
    let similar_results = if !content.is_empty() {
        state
            .memory
            .search(&project.id, &project.slug, content, 5)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Collect related memory IDs to exclude from similar
    let related_ids: std::collections::HashSet<String> =
        links.iter().map(|l| l.target_id.clone()).collect();

    // Filter out the memory itself AND any already-related memories from similar results
    let similar: Vec<_> = similar_results
        .into_iter()
        .filter(|r| r.memory.id != params.memory_id && !related_ids.contains(&r.memory.id))
        .map(|r| {
            let mut obj = serde_json::json!({
                "id": r.memory.id,
                "title": r.memory.title,
                "content_preview": r.memory.content.as_deref()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect::<String>(),
                "file_path": r.memory.file_path,
                "score": r.score
            });
            // Include line range for chunk memories
            if let Some(line_start) = r.memory.line_start {
                obj["line_start"] = serde_json::json!(line_start);
            }
            if let Some(line_end) = r.memory.line_end {
                obj["line_end"] = serde_json::json!(line_end);
            }
            obj
        })
        .collect();

    let mut memory_json = serde_json::json!({
        "id": memory.id,
        "title": memory.title,
        "content": memory.content,
        "author": memory.author,
        "source": memory.source,
        "file_path": memory.file_path
    });
    // Include line range for chunk memories
    if let Some(line_start) = memory.line_start {
        memory_json["line_start"] = serde_json::json!(line_start);
    }
    if let Some(line_end) = memory.line_end {
        memory_json["line_end"] = serde_json::json!(line_end);
    }

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "memory": memory_json,
        "related": related,
        "similar": similar
    }))?)
}

async fn execute_memory_update(state: &AppState, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: String,
        memory_id: String,
        content: Option<String>,
        title: Option<String>,
        #[serde(default)]
        tags: Option<Vec<String>>,
    }

    let params: Params = serde_json::from_value(args)?;

    // Get project
    let project = db::get_project_by_id_or_slug(&state.db, &params.project).await?;

    // Get the memory to check its source
    let memory = state
        .memory
        .get(&project.id, &params.memory_id)
        .await?
        .ok_or_else(|| Error::NotFound("Memory not found".into()))?;

    // Only allow updating agent memories via MCP
    let source = memory.source.as_deref().unwrap_or("agent");
    if source != "agent" {
        return Err(Error::Validation(format!(
            "Cannot update {} memory via MCP. Only agent memories can be updated. File and git memories are managed by the indexer.",
            source
        )));
    }

    // Build update struct
    let update = MemoryUpdate {
        content: params.content,
        title: params.title,
        tags: params.tags,
        keywords: None,
        context: None,
        status: None,
        assignee: None,
        metadata: None,
    };

    // Update memory via service (handles SQLite + fold/ + Qdrant)
    let updated = state
        .memory
        .update(&project.id, &project.slug, &params.memory_id, update)
        .await?;

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "id": updated.id,
        "title": updated.title,
        "content": truncate_words(updated.content.as_deref().unwrap_or(""), 200),
        "author": updated.author,
        "source": updated.source,
        "tags": updated.tags_vec(),
        "updated_at": updated.updated_at.to_rfc3339()
    }))?)
}

async fn execute_memory_delete(state: &AppState, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: String,
        memory_id: String,
    }

    let params: Params = serde_json::from_value(args)?;

    // Get project
    let project = db::get_project_by_id_or_slug(&state.db, &params.project).await?;

    // Get the memory to check its source
    let memory = state
        .memory
        .get(&project.id, &params.memory_id)
        .await?
        .ok_or_else(|| Error::NotFound("Memory not found".into()))?;

    // Only allow deleting agent memories via MCP
    let source = memory.source.as_deref().unwrap_or("agent");
    if source != "agent" {
        return Err(Error::Validation(format!(
            "Cannot delete {} memory via MCP. Only agent memories can be deleted. File and git memories are managed by the indexer.",
            source
        )));
    }

    // Delete the memory (handles SQLite, Qdrant, and fold/ file cleanup)
    state
        .memory
        .delete(&project.id, &project.slug, &params.memory_id)
        .await?;

    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "deleted": true,
        "memory_id": params.memory_id,
        "project": project.slug
    }))?)
}

// ============================================================================
// Setup / Onboarding Tool
// ============================================================================

/// Build agent instruction template for git-indexed projects (GitHub, GitLab).
///
/// These projects use build-chat/*.md files for session persistence, committed
/// to the repository and indexed by Fold on push.
fn build_git_agent_instructions_template(slug: &str) -> String {
    format!(
        r#"## Remember (Persist Progress to Fold)

**IMPORTANT: This is a git-indexed Fold project. Do NOT call `memory_add`, `memory_update`, or `memory_delete` -- these MCP tools only work for local projects and will fail with a session error. Instead, write `build-chat/*.md` files and commit them. Fold indexes them automatically on push.**
Capture the current session's progress into a `build-chat/` markdown file. This preserves decisions, ideas, and context so that future sessions (and Fold's semantic index) can recall what happened.

### Build-chat directory

Write session files to `build-chat/` at the repository root. This directory is tracked in the git repository and indexed by Fold automatically on push. If your workspace has multiple repos or subdirectories, adjust the path to point to the correct repo root.
### When to remember

- When the user says **"remember"**, **"save progress"**, **"save session"**, or similar
- **Before committing** -- capture what was done and why before the commit
- **After context compression** -- when your conversation context is about to be truncated, persist what matters first
- **At natural breakpoints** -- finishing a feature, resolving a bug, completing a design discussion
- **When important decisions are made** -- architectural choices, trade-offs, things ruled out

### Procedure

1. **Pick a slug** -- a short kebab-case name describing the session's main topic.
2. **Write the file** to `build-chat/<slug>.md` with three sections:

```
# <Title>

## Summary
<Short paragraph: what was the goal, what happened, what was the result>

## Transcript
<Compressed chronological walkthrough of the session. Write it as a narrative
of what was done, not a chat log. Include the key back-and-forth, what was
tried, what worked, what failed, and why. Keep it tight but complete enough
that a reader can follow the full story without the original conversation.>

## Decisions
<Bulleted list of every notable choice, decision, or conclusion reached
during the session. Include rationale where it is not obvious. Cover
architectural choices, trade-offs, things that were explicitly ruled out,
and anything a future session should know.>
```

3. **Be compressed** -- strip filler, greetings, and repetition. Keep only what matters.

---

## Fold -- Semantic Codebase Search

This project is indexed in Fold under the project slug `{slug}`. Use Fold's semantic search to understand the codebase before making changes.

### How to search

Call `memory_search` with:
- **project**: `{slug}`
- **query**: A natural-language description of what you are looking for. Descriptive phrases work far better than keywords (e.g. "how user authentication tokens are validated and refreshed" rather than "auth tokens").
- **limit**: Number of results (default 10, raise if needed).
- **source** (optional): Filter by `"file"` for indexed source files, `"agent"` for session memories saved by the agent, or `"git"` for commit-derived context.

### Tips for effective queries
- Be specific and context-rich: "React component that renders the settings page with form validation" beats "settings component".
- Search multiple angles in parallel when exploring a feature -- e.g. one query for the UI layer, another for the service/API layer.
- Results include `file_path`, `title`, `content` (summary), and a relevance `score`. Use the file paths to then read the actual source.
- Agent-source memories contain session summaries, architectural decisions, and specs saved during previous coding sessions. Search these when you need historical context on why something was built a certain way.

### Other useful Fold tools
- `memory_list` -- browse memories by date, tags, or author without a search query.
- `project_stats` -- check indexing status and memory counts."#,
        slug = slug,
    )
}

/// Build agent instruction template for local/filesystem projects.
///
/// These projects can use MCP memory tools directly (memory_add, memory_update,
/// memory_delete) and optionally adopt the fold-memory skill for a full
/// three-layer memory architecture.
fn build_local_agent_instructions_template(slug: &str) -> String {
    format!(
        r#"## Fold -- Semantic Search

This project is indexed in Fold under the project slug `{slug}`. Use Fold's semantic search to understand your files and recall past decisions.

### How to search

Call `memory_search` with:
- **project**: `{slug}`
- **query**: A natural-language description of what you are looking for. Descriptive phrases work far better than keywords.
- **limit**: Number of results (default 10, raise if needed).
- **source** (optional): Filter by `"file"` for indexed source files, `"agent"` for agent-saved memories.

### Tips for effective queries
- Be specific and context-rich: "how the payment service handles refunds" beats "payments".
- Search multiple angles in parallel when exploring a topic.
- Results include `file_path`, `title`, `content` (summary), and a relevance `score`.

### Available Fold tools
- `memory_search` -- semantic search across all indexed content.
- `memory_add` -- store a new memory (decision, session summary, spec). Indexed immediately.
- `memory_update` -- update an existing agent memory.
- `memory_delete` -- delete an agent memory.
- `memory_list` -- browse memories by date, tags, or author.
- `project_stats` -- check indexing status and memory counts.

---

## Memory System

Fold can serve as persistent semantic memory for your agent. Choose one of these integration modes:

### Option A: Use Fold tools directly

Use Fold's MCP tools as a supplementary search and memory layer alongside whatever memory system you already have. This is the simplest setup -- just start using the tools:

```
memory_search(project="{slug}", query="what we decided about authentication")
memory_add(project="{slug}", content="We chose JWT because...", title="Auth decision", tags=["decision"])
memory_list(project="{slug}", sort_by="updated_at", limit=20)
```

Memories added via `memory_add` are indexed immediately and searchable via `memory_search`.

### Option B: Replace your memory system with fold-memory

The `fold-memory` skill provides a complete three-layer memory architecture designed for AI agents:

- **HOT** -- `MEMORY.md` + `short-term.md` loaded into context every session
- **WARM** -- `memory/**/*.md` files searchable via Fold semantic search
- **COLD** -- raw session transcripts (never lost, convertible to searchable markdown)

The skill includes five scripts:
- `recall.sh` -- semantic search across all memories
- `remember.sh` -- store a memory and update the short-term FIFO
- `convert-sessions.sh` -- batch-convert session transcripts to markdown
- `convert-session-single.sh` -- convert a single session transcript
- `session-watcher.sh` -- auto-convert daemon (watches for new sessions)

It also provides a structured workspace layout with directories for concepts, conversations, sessions, dictations, and temporal snapshots.

**For OpenClaw agents** (or other agents with skill support): install the `fold-memory` skill from `skills/fold-memory/` in the Fold repository (https://github.com/1p-dev/fold-community). The skill is designed for OpenClaw but works with any agent that has filesystem access.

**For other agents**: copy the relevant sections from `skills/fold-memory/SKILL.md` into your agent instructions file. The key sections are Memory Architecture, Workspace Layout, and Agent Bootstrap Integration."#,
        slug = slug,
    )
}

async fn execute_setup(
    state: &AppState,
    auth: &crate::middleware::AuthContext,
    args: Value,
) -> Result<String> {
    #[derive(Deserialize)]
    struct Params {
        project: Option<String>,
    }

    let params: Params = serde_json::from_value(args).unwrap_or(Params { project: None });

    if let Some(ref project_ref) = params.project {
        let project = db::get_project_by_id_or_slug(&state.db, project_ref).await?;

        // Gather stats
        let total_memories = db::count_project_memories(&state.db, &project.id)
            .await
            .unwrap_or(0);
        let file_memories = db::count_project_memories_by_source(&state.db, &project.id, "file")
            .await
            .unwrap_or(0);
        let agent_memories = db::count_project_memories_by_source(&state.db, &project.id, "agent")
            .await
            .unwrap_or(0);
        let total_vectors = state
            .qdrant
            .collection_info(&project.slug)
            .await
            .map(|info| info.points_count)
            .unwrap_or(0);

        let text = if project.is_remote() {
            // Git-indexed projects (GitHub, GitLab)
            let git_memories = db::count_project_memories_by_source(&state.db, &project.id, "git")
                .await
                .unwrap_or(0);
            let remote_line = project
                .remote_url()
                .map(|url| format!("- **Repository**: {}\n", url))
                .unwrap_or_default();
            let template = build_git_agent_instructions_template(&project.slug);

            format!(
                r#"# Fold -- Setup for {name}

## What is Fold?

Fold is a semantic knowledge system that indexes your codebase and makes it searchable via natural-language queries. Every source file, commit, and PR is broken into chunks, embedded, and stored in a vector database. You can search this knowledge using `memory_search` to understand code before making changes.

## Project: {name}

- **Slug**: `{slug}`
- **Provider**: {provider}
{remote_line}- **Total memories**: {total_memories} ({file_memories} file, {git_memories} git, {agent_memories} agent)
- **Vector embeddings**: {total_vectors}

This is a **remote repository**. Source code is indexed automatically when commits are pushed. Memories from source files, commits, and PRs are managed by the Fold indexer -- you cannot add or modify them via MCP. You *can* search all of them with `memory_search`.

---

## Configure Your Agent

Before proceeding, **ask the user**:

> Would you like me to configure your agent for Fold integration with this project? This adds two sections to your agent instructions file:
> 1. **Remember** -- a workflow that captures decisions, ideas, and session transcripts into `build-chat/*.md` files, triggered proactively before commits and at natural breakpoints
> 2. **Fold Semantic Search** -- instructions for searching the indexed codebase with your project slug pre-filled
>
> These go in your CLAUDE.md (for Claude Code), .cursorrules (for Cursor), or equivalent agent configuration file.

If they agree, add the template sections below to their agent instructions file. Once added, the `setup` tool does not need to be called again -- the presence of the Fold section in the agent config signals that onboarding is complete.

---

## Agent Instructions Template

Add these sections to the project's agent instructions file (CLAUDE.md, .cursorrules, etc.):

```markdown
{template}
```

**Once you have added these sections (or if the user declines), you do not need to call the `setup` tool again.** The Fold section in the agent instructions file serves as the marker that onboarding is complete. Future sessions will see it and skip straight to using `memory_search`.

---

## Quick Start

You are already connected to Fold. Here is how to use it right now:

### Search the codebase

```
memory_search(project="{slug}", query="how authentication middleware validates tokens")
```

Use natural-language descriptions, not keywords. Be specific and context-rich:
- Good: "React component that renders the delivery tracking map with live driver markers"
- Bad: "map component"

Filter by source: `"file"` for source code, `"git"` for commits/PRs, `"agent"` for saved decisions and session summaries.

### Browse memories

```
memory_list(project="{slug}", sort_by="updated_at", limit=20)
```

### Check project health

```
project_stats(project="{slug}")
```

### Remember

For this remote project, persist progress as `build-chat/*.md` files committed to the repository. They will be indexed by Fold on the next push. Remember to do this before commits and when important decisions are made."#,
                name = project.name,
                slug = project.slug,
                provider = project.provider,
                remote_line = remote_line,
                total_memories = total_memories,
                file_memories = file_memories,
                git_memories = git_memories,
                agent_memories = agent_memories,
                total_vectors = total_vectors,
                template = template,
            )
        } else {
            // Local/filesystem projects
            let template = build_local_agent_instructions_template(&project.slug);

            format!(
                r#"# Fold -- Setup for {name}

## What is Fold?

Fold is a semantic knowledge system that can serve as persistent memory for AI agents. It indexes your files and makes them searchable via natural-language queries. You can store decisions, session summaries, and knowledge that can be recalled semantically in future sessions.

## Project: {name}

- **Slug**: `{slug}`
- **Provider**: {provider}
- **Total memories**: {total_memories} ({file_memories} file, {agent_memories} agent)
- **Vector embeddings**: {total_vectors}

This is a **local project**. You can add, update, and delete agent memories directly via MCP tools (`memory_add`, `memory_update`, `memory_delete`). Files in the project directory are indexed automatically by Fold's filesystem watcher.

---

## Choose Your Integration Mode

Before configuring your agent, **ask the user** which mode they prefer:

> Fold can integrate with your agent in two ways:
>
> **Option A: Alongside your existing memory** -- use Fold's MCP tools (`memory_search`, `memory_add`, `memory_list`) as a supplementary semantic search and memory layer. This is the simplest setup.
>
> **Option B: Replace your memory system** -- adopt the `fold-memory` skill, which provides a complete three-layer memory architecture (hot/warm/cold), recall and remember scripts, and a structured workspace layout. Designed for OpenClaw agents but works with any agent that has filesystem access. The skill is available at `skills/fold-memory/` in the Fold repository (https://github.com/1p-dev/fold-community).
>
> Which would you prefer?

Based on their choice, add the appropriate template sections below to their agent instructions file.

---

## Agent Instructions Template

Add these sections to the project's agent instructions file (CLAUDE.md, .cursorrules, AGENTS.md, or equivalent):

```markdown
{template}
```

**Once you have added these sections (or if the user declines), you do not need to call the `setup` tool again.** The Fold section in the agent instructions file serves as the marker that onboarding is complete.

---

## Quick Start

You are already connected to Fold. Here is how to use it right now:

### Search memories

```
memory_search(project="{slug}", query="what we decided about the database schema")
```

Use natural-language descriptions, not keywords. Be specific and context-rich.

### Add a memory

```
memory_add(project="{slug}", content="We chose PostgreSQL because...", title="Database decision", tags=["decision"])
```

### Browse memories

```
memory_list(project="{slug}", sort_by="updated_at", limit=20)
```

### Check project health

```
project_stats(project="{slug}")
```"#,
                name = project.name,
                slug = project.slug,
                provider = project.provider,
                total_memories = total_memories,
                file_memories = file_memories,
                agent_memories = agent_memories,
                total_vectors = total_vectors,
                template = template,
            )
        };

        Ok(text)
    } else {
        // No project specified -- list available projects
        let role = if auth.is_admin { "admin" } else { "member" };
        let permission_service = crate::services::PermissionService::new(state.db.clone());
        let accessible: std::collections::HashSet<String> = permission_service
            .get_accessible_projects(&auth.user_id, role)
            .await?
            .into_iter()
            .collect();
        let projects: Vec<_> = db::list_projects(&state.db)
            .await?
            .into_iter()
            .filter(|project| {
                auth.allows_project(&project.id)
                    && (auth.is_admin || accessible.contains(&project.id))
            })
            .collect();

        let project_list = if projects.is_empty() {
            if auth.is_admin && !auth.is_project_scoped() {
                "No projects found. Ask the user to create one via the Fold UI or use `github_project_create` (admin only).".to_string()
            } else {
                "No accessible projects found.".to_string()
            }
        } else {
            projects
                .iter()
                .map(|p| {
                    let remote = p
                        .remote_url()
                        .map(|u| format!(" ({})", u))
                        .unwrap_or_default();
                    format!("- `{}` -- {}{}", p.slug, p.name, remote)
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let text = format!(
            r#"# Fold -- Setup

## What is Fold?

Fold is a semantic knowledge system that indexes codebases and makes them searchable via natural-language queries. Every source file, commit, and PR is broken into chunks, embedded, and stored in a vector database.

## Available Projects

{project_list}

To get project-specific instructions with your slug pre-filled, call this tool again with the project slug:

```
setup(project="<slug>")
```

This will return tailored onboarding instructions, the agent config template sections, search examples, and project stats.

**Note:** You only need to call `setup` once. After the agent instructions file (CLAUDE.md, .cursorrules, etc.) contains a Fold section, you are fully configured and should skip this tool in future sessions."#,
            project_list = project_list,
        );

        Ok(text)
    }
}
