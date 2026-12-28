# REST API Reference

Fold provides a comprehensive REST API for memory management, search, knowledge graph operations, and authentication. All endpoints use JSON for request and response bodies. Most endpoints require Bearer token authentication.

## Base URL

```
https://fold.example.com
```

Replace `fold.example.com` with your Fold instance URL. Routes are served from the root path (there is no `/api` prefix).

## Authentication

### Bearer Tokens

Most endpoints require a Bearer token in the `Authorization` header:

```bash
curl -H "Authorization: Bearer fold_xxxxxxxxxxxxxxxxxxxxxxxxxxxx" \
  https://fold.example.com/projects
```

API tokens are created by authenticated users and always remain limited by the owner's current project permissions. A token can also be limited to named projects, made read-only, or both. Its effective authority is the intersection of those limits and the owner's live direct or group-based access, including for administrators. See [Limited and read-only tokens](./Users-and-API-Keys.md#limited-and-read-only-tokens) for what each one can reach, and [Project Pause, Health and Token Usage API](./Project-Runtime-API.md) for the project-authorisation rules used by the runtime endpoints.

### Session Cookies

Web UI endpoints use session cookies (httpOnly, secure):

```bash
curl -b "session=..." https://fold.example.com/api/auth/me
```

## Error Responses

All errors follow this format:

```json
{
  "error": {
    "code": "INVALID_TOKEN",
    "message": "API token is invalid or expired",
    "status": 401,
    "details": {
      "field": "authorization"
    }
  }
}
```

### Common Error Codes

| Code | Status | Meaning |
|------|--------|---------|
| `INVALID_TOKEN` | 401 | Bearer token missing, invalid, or expired |
| `FORBIDDEN` | 403 | Token doesn't have access to this project |
| `NOT_FOUND` | 404 | Resource doesn't exist |
| `CONFLICT` | 409 | Resource already exists |
| `RATE_LIMITED` | 429 | Too many requests, retry after delay |
| `INTERNAL_ERROR` | 500 | Server error (check logs) |
| `SERVICE_UNAVAILABLE` | 503 | Qdrant or external service down |

---

## Projects

### Create Project

**Endpoint**: `POST /projects`

**Auth**: Bearer token (admin only)

**Description**: Create a new project. Every project is a repository with a provider type and root path. Restricted to global admin users with an unscoped token (non-admins receive `403 Forbidden`).

> **Fold 0.6.3 and earlier skip every folder named `packages` inside a project.** Nothing inside one is indexed, and no setting changes that. 0.6.4 and later index them, apart from installed dependencies.

**Request**:
```json
{
  "slug": "my-app",
  "name": "My Application",
  "description": "Optional description",
  "provider": "local",
  "root_path": "/path/to/project",
  "remote_owner": null,
  "remote_repo": null,
  "remote_branch": null,
  "access_token": null,
  "paused": false,
  "webhook": true
}
```

**Provider Types**:
- `local` - Local filesystem directory (requires `root_path`)
- `github` - GitHub repository (requires `remote_owner`, `remote_repo`, `access_token`)
- `gitlab` - GitLab repository (requires `remote_owner`, `remote_repo`, `access_token`)

> **GitLab is not fully supported yet.** From 0.6.4, Fold refuses repository and branch lists, commit sync and commit history for GitLab, and says so. Do not use a self-hosted GitLab with it. On 0.6.3 and earlier, do not connect a GitLab account or add a GitLab project or token. If you connected a GitLab account, added a GitLab project or token, or signed in to Fold with GitLab on 0.6.3 or earlier, replace that GitLab token: it may have been sent to another service.

**Parameters**:
- `slug` (required) - URL-friendly identifier
- `name` (required) - Display name
- `description` (optional) - Project description
- `provider` (required) - One of: local, github, gitlab
- `root_path` (required for `local`) - Path where fold/ directory lives
- `remote_owner` (optional) - GitHub/GitLab username or organisation
- `remote_repo` (optional) - Repository name
- `remote_branch` (optional) - Branch to index (default: main). **Confirm the correct branch before creating the project.** Repositories may use `main`, `master`, `develop`, or another default.
- `access_token` (optional) - GitHub/GitLab personal access token
- `paused` (optional, default: `false`) - When `true`, creates the project in a paused state so no initial sync or reindex job is queued until resumed (`DELETE /projects/:id/pause`)
- `webhook` (optional, default: `true`) - When `false`, skips registering a push/PR webhook on remote GitHub/GitLab repositories (sync by schedule or manual trigger instead)

**Response**: 200 OK

```json
{
  "id": "proj_abc123",
  "slug": "my-app",
  "name": "My Application",
  "description": "Optional description",
  "provider": "local",
  "root_path": "/path/to/project",
  "created_at": "2026-02-03T10:00:00Z"
}
```

### List Projects

**Endpoint**: `GET /projects`

**Auth**: Bearer token

**Description**: List all projects your token can access.

**Query Parameters**:
- `limit` (default: 50) - Max projects to return
- `offset` (default: 0) - Pagination offset

**Response**: 200 OK

```json
{
  "projects": [
    {
      "id": "proj_abc123",
      "slug": "my-app",
      "name": "My Application",
      "description": "...",
      "created_at": "2026-02-03T10:00:00Z",
      "memory_count": 5432,
      "last_activity": "2026-02-03T14:22:00Z"
    }
  ],
  "total": 1,
  "limit": 50,
  "offset": 0
}
```

### Get Project

**Endpoint**: `GET /projects/:slug`

**Auth**: Bearer token

**Description**: Get details about a specific project.

**Path Parameters**:
- `slug` - Project slug (e.g., "my-app")

**Response**: 200 OK

```json
{
  "id": "proj_abc123",
  "slug": "my-app",
  "name": "My Application",
  "description": "...",
  "provider": "github",
  "root_path": "/path/to/project",
  "remote_owner": "myorg",
  "remote_repo": "myrepo",
  "remote_branch": "main",
  "created_at": "2026-02-03T10:00:00Z",
  "stats": {
    "total_memories": 5432,
    "last_activity": "2026-02-03T14:22:00Z"
  }
}
```

### Trigger Sync

**Endpoint**: `POST /projects/:slug/sync`

**Auth**: Bearer token

**Description**: Bring the project up to date. Queues a `reindex_repo` job without `force`: new and changed files are indexed, files that are gone are removed, and unchanged files are skipped without LLM calls. For a GitHub or GitLab project the server pulls the tracked branch first, and a `sync_commits` job is queued as well.

**Response**: 200 OK

```json
{
  "project_id": "550e8400-e29b-41d4-a716-446655440000",
  "new_commits": 0,
  "job_id": "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
  "message": "Sync queued for my-app: file index and commit sync jobs running in background"
}
```

`job_id` is the file job. It is `null` while the project is paused: the sync runs when the project resumes. `new_commits` is always `0`, because commits are synced in the background.

### Pause, Health and Token Usage

Fold exposes project-authorised endpoints for durable indexing pause and resume, fast sanitised project health, and seven-day per-project token accounting:

- `PUT /projects/:id/pause`
- `DELETE /projects/:id/pause`
- `GET /projects/:id/health`
- `GET /projects/:id/token-usage`

These endpoints support project IDs or slugs. Pause and resume require project write authority; health and token usage require project read authority. See the complete [Project Pause, Health and Token Usage API](./Project-Runtime-API.md) reference for request and response schemas, state transitions, status enums, retention rules, queue guarantees, and agent workflows.

---

## Memories

All memories use a unified model with a `source` field (File, Agent, Git).

### Create Memory

**Endpoint**: `POST /projects/:slug/memories`

**Auth**: Bearer token

**Description**: Create a new memory manually or via agent.

**Request**:
```json
{
  "title": "Session Management Notes",
  "type": "session",
  "source": "Agent",
  "content": "Today we refactored session handling...",
  "keywords": ["sessions", "auth"],
  "tags": ["refactoring", "backend"],
  "auto_metadata": true
}
```

**Parameters**:
- `title` (required) - Human-readable title
- `type` (required) - Memory type: codebase, session, spec, decision, commit, pr, task, general
- `source` (required) - File, Agent, or Git
- `content` (required) - Memory content (markdown)
- `keywords` (optional) - Key terms (array, max 15)
- `tags` (optional) - Category tags (array, max 6)
- `auto_metadata` (optional) - Auto-analyse content (default: false)

**Response**: 201 Created

```json
{
  "id": "aBcD123456789abc",
  "project_id": "proj_abc123",
  "title": "Session Management Notes",
  "type": "session",
  "source": "Agent",
  "author": "user_123",
  "keywords": ["sessions", "auth"],
  "tags": ["refactoring", "backend"],
  "context": "Session management refactoring...",
  "created_at": "2026-02-03T10:30:00Z",
  "updated_at": "2026-02-03T10:30:00Z"
}
```

### List Memories

**Endpoint**: `GET /projects/:slug/memories`

**Auth**: Bearer token

**Description**: List memories in a project.

**Query Parameters**:
- `limit` (default: 50) - Max memories to return
- `offset` (default: 0) - Pagination offset
- `source` (optional) - Filter by source (File, Agent, Git)
- `type` (optional) - Filter by type (codebase, session, spec, etc.)
- `sort` (optional) - Sort by: created_at, updated_at, relevance

**Response**: 200 OK

```json
{
  "memories": [
    {
      "id": "aBcD123456789abc",
      "title": "Authentication Service",
      "type": "codebase",
      "source": "File",
      "file_path": "src/auth/service.ts",
      "language": "typescript",
      "created_at": "2026-02-03T10:30:00Z"
    }
  ],
  "total": 5432,
  "limit": 50,
  "offset": 0
}
```

### Get Memory

**Endpoint**: `GET /projects/:slug/memories/:id`

**Auth**: Bearer token

**Description**: Get a specific memory with full content.

**Path Parameters**:
- `slug` - Project slug
- `id` - Memory ID (16-char hash)

**Response**: 200 OK

```json
{
  "id": "aBcD123456789abc",
  "project_id": "proj_abc123",
  "title": "Authentication Service",
  "type": "codebase",
  "source": "File",
  "file_path": "src/auth/service.ts",
  "language": "typescript",
  "author": "system",
  "keywords": ["auth", "jwt", "security"],
  "tags": ["auth", "typescript"],
  "context": "Implements JWT-based authentication...",
  "content": "Full markdown content...",
  "created_at": "2026-02-03T10:30:00Z",
  "updated_at": "2026-02-03T10:30:00Z",
  "retrieval_count": 47,
  "last_accessed": "2026-02-03T14:15:00Z"
}
```

### Update Memory

**Endpoint**: `PUT /projects/:slug/memories/:id`

**Auth**: Bearer token

**Description**: Update memory metadata or content.

**Request**:
```json
{
  "title": "New title",
  "content": "Updated content",
  "keywords": ["new", "keywords"],
  "tags": ["new", "tags"],
  "context": "Updated context"
}
```

**Response**: 200 OK

```json
{
  "id": "aBcD123456789abc",
  "title": "New title",
  "content": "Updated content",
  "keywords": ["new", "keywords"],
  "tags": ["new", "tags"],
  "context": "Updated context",
  "updated_at": "2026-02-03T15:00:00Z"
}
```

### Delete Memory

**Endpoint**: `DELETE /projects/:slug/memories/:id`

**Auth**: Bearer token

**Description**: Delete a memory and its relationships.

**Response**: 204 No Content

---

## Search and Context

### Semantic Search

**Endpoint**: `POST /projects/:slug/search`

**Auth**: Bearer token

**Description**: Search memories by meaning using embeddings and optional decay weighting.

**Request**:
```json
{
  "query": "How do we handle user authentication?",
  "limit": 10,
  "offset": 0,
  "type": null,
  "source": null,
  "include_decay": true,
  "decay_weight": 0.3
}
```

**Parameters**:
- `query` (required) - Natural language search query
- `limit` (default: 10) - Max results
- `offset` (default: 0) - Pagination
- `type` (optional) - Filter by memory type
- `source` (optional) - Filter by source
- `include_decay` (default: true) - Apply memory decay weighting
- `decay_weight` (default: 0.3) - Strength weighting (0=pure semantic, 1=pure strength)

**Response**: 200 OK

```json
{
  "results": [
    {
      "id": "aBcD123456789abc",
      "title": "Authentication Service",
      "type": "codebase",
      "source": "File",
      "relevance": 0.95,
      "decay_strength": 0.87,
      "combined_score": 0.92,
      "snippet": "Handles JWT validation and session management..."
    },
    {
      "id": "f0123456789abcde",
      "title": "Use JWT for authentication",
      "type": "decision",
      "source": "Agent",
      "relevance": 0.91,
      "decay_strength": 0.92,
      "combined_score": 0.91,
      "snippet": "We chose JWT because it is stateless and scalable..."
    }
  ],
  "total": 34,
  "limit": 10,
  "offset": 0
}
```

### Get Context (Holographic)

**Endpoint**: `POST /projects/:slug/context/:id`

**Auth**: Bearer token

**Description**: Get holographic context around a memory - includes related memories and nested relationships.

**Request**:
```json
{
  "depth": 2
}
```

**Parameters**:
- `depth` (default: 2) - How deep to traverse relationships (1-3)

**Response**: 200 OK

```json
{
  "memory": {
    "id": "aBcD123456789abc",
    "title": "Authentication Service",
    "type": "codebase",
    "source": "File",
    "content": "..."
  },
  "related_memories": [
    {
      "id": "f0123456789abcde",
      "title": "Use JWT for authentication",
      "type": "decision",
      "link_type": "Related",
      "relevance": 0.92
    },
    {
      "id": "9a8b7c6d5e4f3g2h",
      "title": "Session Timeout Policy",
      "type": "decision",
      "link_type": "Related",
      "relevance": 0.87
    }
  ],
  "similar_memories": [
    {
      "id": "c1234d5678e9f0g1",
      "title": "OAuth Integration",
      "type": "codebase",
      "relevance": 0.81
    }
  ],
  "depth_traversed": 2
}
```

---

## Memory Links

### Create Link

**Endpoint**: `POST /projects/:slug/memories/:id/links`

**Auth**: Bearer token

**Description**: Create a relationship between two memories.

**Request**:
```json
{
  "target_id": "f0123456789abcde",
  "link_type": "Related",
  "metadata": {
    "confidence": 0.92,
    "reasoning": "Both about authentication"
  }
}
```

**Parameters**:
- `target_id` (required) - Target memory ID
- `link_type` (required) - Related, References, DependsOn, or Modifies
- `metadata` (optional) - Additional metadata

**Response**: 201 Created

```json
{
  "id": "link_123",
  "source_id": "aBcD123456789abc",
  "target_id": "f0123456789abcde",
  "link_type": "Related",
  "metadata": {
    "confidence": 0.92,
    "reasoning": "Both about authentication"
  },
  "created_at": "2026-02-03T10:30:00Z"
}
```

### List Links

**Endpoint**: `GET /projects/:slug/memories/:id/links`

**Auth**: Bearer token

**Description**: List all links connected to a memory.

**Query Parameters**:
- `direction` (optional) - incoming, outgoing, or both (default: both)

**Response**: 200 OK

```json
{
  "links": [
    {
      "id": "link_123",
      "source_id": "aBcD123456789abc",
      "target_id": "f0123456789abcde",
      "link_type": "Related",
      "direction": "outgoing"
    }
  ],
  "total": 3
}
```

### Delete Link

**Endpoint**: `DELETE /projects/:slug/memories/:id/links/:link_id`

**Auth**: Bearer token

**Description**: Remove a link between memories.

**Response**: 204 No Content

---

## Authentication

### List Auth Providers

**Endpoint**: `GET /auth/providers`

**Auth**: None (public)

**Description**: Get available login providers.

**Response**: 200 OK

```json
{
  "providers": [
    {
      "id": "google",
      "display_name": "Google",
      "icon": "google"
    },
    {
      "id": "github",
      "display_name": "GitHub",
      "icon": "github"
    }
  ]
}
```

### Initiate Login

**Endpoint**: `GET /auth/login/:provider`

**Auth**: None (public)

**Description**: Redirect user to OIDC/OAuth provider login.

**Path Parameters**:
- `provider` - Provider ID from `/auth/providers`

**Response**: 302 Redirect

Redirects to provider's authorization endpoint.

### Login Callback

**Endpoint**: `GET /auth/callback/:provider`

**Auth**: None (public)

**Description**: OAuth/OIDC callback endpoint (called by auth provider).

**Query Parameters**:
- `code` - Authorization code from provider
- `state` - CSRF protection state

**Response**: 302 Redirect

Redirects to UI with session cookie set.

### Get Current User

**Endpoint**: `GET /auth/me`

**Auth**: Bearer token or session

**Description**: Get current authenticated user's details.

**Response**: 200 OK

```json
{
  "id": "user_abc123",
  "provider": "google",
  "email": "jane@example.com",
  "display_name": "Jane Doe",
  "avatar_url": "https://...",
  "accessible_projects": [
    { "id": "proj_1", "slug": "myapp", "name": "My App" }
  ]
}
```

### Bootstrap Admin

**Endpoint**: `POST /auth/bootstrap`

**Auth**: None (requires `ADMIN_BOOTSTRAP_TOKEN` in server config)

**Description**: Create the first admin user. Only works when no admin users exist and the configured bootstrap token is provided.

**Request**:
```json
{
  "token": "your-bootstrap-token-from-env",
  "email": "admin@example.com",
  "name": "Admin"
}
```

**Response**: 200 OK

```json
{
  "user_id": "550e8400-e29b-41d4-a716-446655440000",
  "api_token": "fold_<8-char-prefix>_<32-char-secret>",
  "message": "Admin user created successfully"
}
```

### Logout

**Endpoint**: `POST /auth/logout`

**Auth**: Session cookie

**Description**: Clear session and invalidate token.

**Request**: (empty body)

**Response**: 204 No Content

---

## Connected Accounts

### List Connections

**Endpoint**: `GET /auth/connections`

**Auth**: Bearer token or session

**Description**: List the current user's connected GitHub/GitLab accounts.

**Response**: 200 OK

```json
{
  "connections": [
    {
      "id": "conn_abc123",
      "provider": "github",
      "username": "octocat",
      "created_at": "2026-02-03T10:00:00Z"
    }
  ]
}
```

### Delete Connection

**Endpoint**: `DELETE /auth/connections/:connection_id`

**Auth**: Bearer token or session

**Description**: Disconnect a linked account.

**Response**: 204 No Content

### List Connection Repos

**Endpoint**: `GET /auth/connections/:connection_id/repos`

**Auth**: Bearer token or session

**Description**: List repositories accessible via this connected account.

**Response**: 200 OK

### Connect Provider

**Endpoint**: `GET /auth/connect/:provider`

**Auth**: Session cookie only (API tokens are refused)

**Description**: Initiate OAuth flow to connect a GitHub or GitLab account. Requires a signed-in browser session cookie (`fold_session`); API tokens (`?token=` or `Authorization` header) are refused with `403 Forbidden`. Redirects the user to the provider.

> **GitLab is not fully supported yet.** From 0.6.4, Fold refuses repository and branch lists, commit sync and commit history for GitLab, and says so. Do not use a self-hosted GitLab with it. On 0.6.3 and earlier, do not connect a GitLab account or add a GitLab project or token. If you connected a GitLab account, added a GitLab project or token, or signed in to Fold with GitLab on 0.6.3 or earlier, replace that GitLab token: it may have been sent to another service.

**Response**: 307 Temporary Redirect

---

## API Token Management

### List My Tokens

**Endpoint**: `GET /auth/tokens`

**Auth**: Bearer token or session

**Description**: List all API tokens created by current user.

**Query Parameters**:
- `limit` (default: 50) - Max tokens to return
- `offset` (default: 0) - Pagination

**Response**: 200 OK

```json
{
  "tokens": [
    {
      "id": "token_abc123",
      "name": "Claude Code Token",
      "created_at": "2026-01-15T10:00:00Z",
      "last_used": "2026-02-03T14:22:00Z",
      "project_ids": null,
      "read_only": false
    }
  ],
  "total": 2
}
```

`project_ids` lists the projects the token is limited to. `null` means the token has no project limit.

### Create Token

**Endpoint**: `POST /auth/tokens`

**Auth**: Session cookie (all users) or unrestricted Bearer token (admin only)

**Description**: Create a new API token. Non-admin users can create API tokens only from a signed-in browser session, never by presenting an API token (`403 Forbidden`). Admins can also create tokens with an unrestricted API token; project-scoped and read-only tokens are always refused.

**Request**:
```json
{
  "name": "Claude Code Token",
  "project_ids": ["my-app"],
  "read_only": true
}
```

- `name` (required)
- `project_ids` (optional) - Project IDs or slugs to limit the token to. Leave it out for every project the token's user can reach
- `read_only` (optional, default `false`) - Whether the token can only read
- `expires_in_days` (optional) - Days until the token expires
- `user_id` (optional, admin only) - Create the token for another user

**Response**: 200 OK

```json
{
  "id": "token_abc123",
  "name": "Claude Code Token",
  "token": "fold_xxxxxxxxxxxxxxxxxxxxxxxxxxxx",
  "created_at": "2026-02-03T10:00:00Z",
  "project_ids": ["550e8400-e29b-41d4-a716-446655440000"],
  "read_only": true
}
```

**Errors**: `400` if `project_ids` is an empty list; `404` if a named project does not exist or the token's user cannot read it. No token is created in either case.

**Note**: Token value is only shown once at creation. Store it securely.

The token remains limited by the current authority of its user. `project_ids` and `read_only` only narrow that further. The response repeats the limits that were stored, so check them there: a Fold server from before these fields existed ignores them and creates an unrestricted token.

### Revoke Token

**Endpoint**: `DELETE /auth/tokens/:token_id`

**Auth**: Bearer token or session

**Description**: Revoke an API token.

**Response**: 204 No Content

---

## Webhooks

### GitHub Webhook

**Endpoint**: `POST /webhooks/github/:project_id`

**Auth**: None (webhook token verification)

**Description**: GitHub push webhook endpoint. Called automatically when code is pushed to a project with `provider: github`.

**Request**: GitHub push event payload

**Response**: 200 OK

```json
{
  "status": "received",
  "job_id": "job_abc123"
}
```

### GitLab Webhook

**Endpoint**: `POST /webhooks/gitlab/:project_id`

**Auth**: None (webhook token verification)

**Description**: GitLab push webhook endpoint. Called automatically when code is pushed to a project with `provider: gitlab`.

> **GitLab is not fully supported yet.** From 0.6.4, Fold refuses repository and branch lists, commit sync and commit history for GitLab, and says so. Do not use a self-hosted GitLab with it. On 0.6.3 and earlier, do not connect a GitLab account or add a GitLab project or token. If you connected a GitLab account, added a GitLab project or token, or signed in to Fold with GitLab on 0.6.3 or earlier, replace that GitLab token: it may have been sent to another service.

**Request**: GitLab push event payload

**Response**: 200 OK

```json
{
  "status": "received",
  "job_id": "job_abc123"
}
```

---

## Status and Health

### Health Check

**Endpoint**: `GET /health`

**Auth**: None (public)

**Description**: Check if Fold server is running and healthy.

**Response**: 200 OK

```json
{
  "status": "healthy",
  "version": "2.0.0",
  "timestamp": "2026-02-03T15:00:00Z",
  "dependencies": {
    "database": "ok",
    "qdrant": "ok",
    "llm": "ok"
  }
}
```

### Readiness Check

**Endpoint**: `GET /health/ready`

**Auth**: None (public)

**Description**: Readiness probe checking database, Qdrant, and cached embedding probe status. Returns `200 OK` (`ready: true`) whenever the database and Qdrant are healthy (`503 Service Unavailable` otherwise); degraded, unknown, or unconfigured embeddings keep readiness `200 OK` so a provider outage does not pull a pod out of rotation. Because this endpoint is unauthenticated, failing check `message` fields carry only the HTTP status code (when present) and a general reason (for example `"Embedding provider returned 403 (authentication failed)"`, `"Database unavailable"`, `"Qdrant unavailable"`), never raw upstream error bodies or internal endpoints. Unrestricted admins can read full raw embedding errors on authenticated `GET /status` and server logs.

### System Status

**Endpoint**: `GET /status`

**Auth**: Bearer token or session (refused for project-scoped tokens)

**Description**: Detailed system status covering database, Qdrant, embedding and LLM availability, job queue counts, maintenance flags, and recent guard refusals. Unrestricted server admins see configured provider/model names and the raw last provider error; non-admin users and restricted API tokens receive `null` for `llm.provider` and `llm.model`, an empty string for `embeddings.model`, and only the HTTP status code and a general reason for `llm.error` and `embeddings.error`.

### Job Queue Status

**Endpoint**: `GET /status/jobs` (and project alias `GET /projects/:id/jobs`)

**Auth**: Bearer token or session

**Description**: Get overview of background job queue. Finished jobs are listed and counted until they pass their [retention age](./Configuration.md#job-history-retention). Unrestricted server admins see the full raw `error` text; non-admin project members and restricted API tokens receive only the HTTP status code (when present) and a general reason without provider names, credentials, or raw upstream response bodies.

**Query Parameters**:
- `status` (optional) - Filter by status (pending, processing, completed, failed)
- `limit` (default: 50) - Max jobs to return

**Response**: 200 OK

```json
{
  "jobs": [
    {
      "id": "job_abc123",
      "project_id": "proj_abc123",
      "job_type": "index_repo",
      "status": "processing",
      "progress": { "files_processed": 42, "files_total": 100 },
      "created_at": "2026-02-03T10:00:00Z",
      "started_at": "2026-02-03T10:05:00Z"
    }
  ],
  "total": 1,
  "pending_count": 3,
  "processing_count": 1,
  "completed_count": 156
}
```

### Job Details

**Endpoint**: `GET /status/jobs/:id`

**Auth**: Bearer token or session

**Description**: Get detailed information about a specific job. Returns `404` once a finished job has passed its [retention age](./Configuration.md#job-history-retention). For non-admin project members and restricted API tokens, `error` is sanitised to the HTTP status code and a general reason; unrestricted server admins keep the full text.

**Response**: 200 OK

```json
{
  "id": "job_abc123",
  "project_id": "proj_abc123",
  "job_type": "index_repo",
  "status": "processing",
  "progress": {
    "files_processed": 42,
    "files_total": 100,
    "current_file": "src/auth.ts",
    "percent": 42
  },
  "payload": {
    "project_id": "proj_123",
    "branch": "main"
  },
  "attempts": 1,
  "error": null,
  "created_at": "2026-02-03T10:00:00Z",
  "started_at": "2026-02-03T10:05:00Z"
}
```

### Job Logs

**Endpoint**: `GET /status/jobs/:id/logs`

**Auth**: Bearer token or session

**Description**: Return per-job log lines. Unrestricted server admins see the full raw log messages and structured metadata. For non-admin project members and restricted API tokens, provider and upstream error lines are sanitised to the HTTP status code (when present) and a general reason (preserving benign progress lines and relative file paths), and per-entry `metadata` is omitted (`null`).

**Query Parameters**:
- `level` (optional) - Minimum log level (`info`, `warn`, `error`)
- `limit` (default: 100, max: 1000) - Max log entries to return

**Response**: 200 OK

```json
{
  "job_id": "550e8400-e29b-41d4-a716-446655440000",
  "logs": [
    {
      "id": "1",
      "level": "error",
      "message": "Failed to index src/auth.ts: LLM provider returned 429 (rate limited)",
      "metadata": null,
      "created_at": "2026-02-03T10:05:12Z"
    }
  ],
  "total": 1
}
```

---

## Model Context Protocol (MCP)

Fold exposes all tools via MCP for AI agents.

### MCP Endpoint

**Endpoint**: `POST /mcp`

**Auth**: Bearer token in header

**Description**: JSON-RPC endpoint for MCP tool calls.

**Request Format**:
```json
{
  "jsonrpc": "2.0",
  "id": "request-id",
  "method": "tools/call",
  "params": {
    "name": "tool_name",
    "arguments": {
      "project": "my-project",
      "query": "..."
    }
  }
}
```

**Response Format**:
```json
{
  "jsonrpc": "2.0",
  "id": "request-id",
  "result": {
    "type": "text",
    "text": "Result as JSON or markdown"
  }
}
```

See [MCP Tools Reference](MCP-Tools-Reference.md) for complete tool documentation.

---

## Users

### List Users

**Endpoint**: `GET /users`

**Auth**: Bearer token or session

**Description**: List all users. Available to any authenticated user.

**Response**: 200 OK

### Create User

**Endpoint**: `POST /users`

**Auth**: Bearer token or session (admin only)

**Description**: Create a new user.

### Get User

**Endpoint**: `GET /users/:id`

**Auth**: Bearer token or session

### Update User

**Endpoint**: `PUT /users/:id`

**Auth**: Bearer token or session (admin only)

### Delete User

**Endpoint**: `DELETE /users/:id`

**Auth**: Bearer token or session (admin only)

**Response**: 204 No Content

---

## Groups

### List Groups

**Endpoint**: `GET /groups`

**Auth**: Bearer token or session

### Create Group

**Endpoint**: `POST /groups`

**Auth**: Bearer token or session (admin only)

### Get Group

**Endpoint**: `GET /groups/:id`

**Auth**: Bearer token or session

### Update Group

**Endpoint**: `PUT /groups/:id`

**Auth**: Bearer token or session (admin only)

### Delete Group

**Endpoint**: `DELETE /groups/:id`

**Auth**: Bearer token or session (admin only)

### List Group Members

**Endpoint**: `GET /groups/:id/members`

**Auth**: Bearer token or session

### Add Group Member

**Endpoint**: `POST /groups/:id/members`

**Auth**: Bearer token or session (admin only)

### Remove Group Member

**Endpoint**: `DELETE /groups/:id/members/:user_id`

**Auth**: Bearer token or session (admin only)

---

## Providers

### List LLM Providers

**Endpoint**: `GET /providers/llm`

**Auth**: Bearer token (admin)

**Description**: List configured LLM providers with their status and priority.

### Create LLM Provider

**Endpoint**: `POST /providers/llm`

**Auth**: Bearer token (admin)

**Description**: `name` is a provider type (`gemini`, `openai`, `anthropic`, `openrouter`, `claudecode`, `ollama`, `openai_compat`), or a label of your own when `provider_type` is set to one of them. With `"projects_only": true` the provider serves only the projects that name it. `PUT /providers/llm/:id` also accepts `projects_only`.

### Delete LLM Provider

**Endpoint**: `DELETE /providers/llm/:id`

**Auth**: Bearer token (admin)

**Description**: Refused with `409` while a project names the provider.

### LLM Usage by Provider

**Endpoint**: `GET /providers/llm/token-usage`

**Auth**: Bearer token (admin)

**Description**: Successful LLM calls of the last seven days, by provider and project: `{"from", "until", "usage": [{"provider_id", "provider_name", "project_id", "project_name", "input_tokens", "output_tokens", "total_tokens", "requests", "estimated_requests"}]}`. `provider_name` is `null` for a provider deleted since. `provider_id` is also `null` for calls recorded before Fold kept the provider.

### Get a Project's LLM Provider

**Endpoint**: `GET /projects/:id/llm-provider`

**Auth**: Bearer token (admin)

**Description**: `{"project_id", "provider": {"id", "name", "enabled"}}`. `provider` is `null` when the project uses the server's providers.

### Choose a Project's LLM Provider

**Endpoint**: `PUT /projects/:id/llm-provider`

**Auth**: Bearer token (admin)

**Description**: Body `{"provider_id": "<id>"}`, or `{"provider_id": null}` for the server's providers. The field is required. An unknown or disabled provider is refused with `400`. See [One Project, One Provider](Configuration.md#one-project-one-provider).

### Test LLM Provider

**Endpoint**: `POST /providers/llm/:id/test`

**Auth**: Bearer token (admin)

**Description**: Send a test request to verify the provider is working.

### List Embedding Providers

**Endpoint**: `GET /providers/embedding`

**Auth**: Bearer token (admin)

### Create Embedding Provider

**Endpoint**: `POST /providers/embedding`

**Auth**: Bearer token (admin)

### Test Embedding Provider

**Endpoint**: `POST /providers/embedding/:id/test`

**Auth**: Bearer token (admin)

---

## Project Members

### List Members

**Endpoint**: `GET /projects/:project_id/members`

**Auth**: Bearer token

**Description**: List members of a project with their roles.

### Add Member

**Endpoint**: `POST /projects/:project_id/members`

**Auth**: Bearer token (project admin)

### Get Member

**Endpoint**: `GET /projects/:project_id/members/:user_id`

**Auth**: Bearer token

---

## Project Configuration

### Get Algorithm Config

**Endpoint**: `GET /projects/:project_id/config`

**Auth**: Bearer token

**Description**: Get the project's decay and search algorithm configuration.

### Update Algorithm Config

**Endpoint**: `PUT /projects/:project_id/config`

**Auth**: Bearer token (project admin)

**Description**: Update decay half-life, strength weight, and other algorithm parameters.

---

## Events

### SSE Event Stream

**Endpoint**: `GET /events`

**Auth**: Bearer token

**Description**: Server-Sent Events stream for real-time updates. Emits job progress, indexing status, and system events filtered to the caller's project access. Unrestricted server admins receive `job:log` events, raw `job:failed` error text, `provider_name` on `provider:available` / `provider:unavailable` events, and raw `health:changed` messages unchanged. Non-admin users and restricted API tokens (project-scoped or read-only) do not receive `job:log`, get sanitised status code and general reason strings on `job:failed` and `health:changed`, and have `provider_name` omitted from provider availability events.

**Response**: `text/event-stream`

---

## Rate Limiting

API endpoints are rate-limited per token:

| Resource | Limit | Window |
|----------|-------|--------|
| Search | 30 | 1 minute |
| Memory Create | 10 | 1 minute |
| List Operations | 60 | 1 minute |
| Other Endpoints | 100 | 1 minute |

Rate limit headers:
```
X-RateLimit-Limit: 30
X-RateLimit-Remaining: 29
X-RateLimit-Reset: 1643817000
```

When rate limited, response is 429 with `Retry-After` header.

---

## Pagination

List endpoints support pagination with `limit` and `offset`:

```bash
# Get first 50
curl "https://fold.example.com/projects/my-app/memories?limit=50&offset=0"

# Get next 50
curl "https://fold.example.com/projects/my-app/memories?limit=50&offset=50"
```

Response includes:
```json
{
  "memories": [...],
  "total": 5432,
  "limit": 50,
  "offset": 0
}
```
