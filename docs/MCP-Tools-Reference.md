# MCP Tools Reference

**Model Context Protocol (MCP) Integration Guide**

The Model Context Protocol exposes Fold's memory system as composable tools for AI agents like Claude Code, Cursor, and Windsurf. This reference covers all available MCP tools and how to use them.

---

## What is MCP?

MCP (Model Context Protocol) is a standard interface that lets AI agents interact with external systems. Think of it as a standardised toolkit making Fold's knowledge accessible to any AI tool.

### Why MCP Matters

Traditional AI agents:
- Read code files directly (slow, limited context)
- Don't understand architectural decisions
- Miss relationships between code and decisions
- Can't learn from team patterns

With Fold + MCP, AI agents:
- Query semantic memory (fast, rich context)
- Understand why code was written
- See relationships across your entire project
- Apply consistent patterns automatically

---

## Connecting Claude Code to Fold

### Step 1: Create an API Token

Create a token as described in [Creating an API Token](./Users-and-API-Keys.md#creating-an-api-token). To limit it to some projects or make it read-only, see [Limited and Read-Only Tokens](./Users-and-API-Keys.md#limited-and-read-only-tokens).

Copy the token (shown only once).

### Step 2: Configure Claude Code

Add Fold as an MCP server:

```bash
claude mcp add -t http -s user fold http://localhost:8765/mcp \
  --header "Authorization: Bearer fold_YOUR_TOKEN_HERE"
```

Or manually edit `~/.claude/settings.json`:

```json
{
  "mcpServers": {
    "fold": {
      "url": "http://localhost:8765/mcp",
      "headers": {
        "Authorization": "Bearer fold_YOUR_TOKEN_HERE"
      }
    }
  }
}
```

### Step 3: Run `fold setup`

Once connected, ask Claude to run `fold setup` in your project. This calls the `setup` MCP tool, which:

- Detects your project and gathers stats (memory counts, indexing status)
- Generates a configuration template for your agent instructions file (CLAUDE.md, .cursorrules, etc.)
- Sets up semantic search, session memory, and progress-saving workflows

```
Claude: "fold setup"
→ Configures Fold for your project
→ Adds search and memory sections to your agent config
→ Ready to use
```

You only need to run `fold setup` once per project. After the Fold section exists in your agent instructions, future sessions skip straight to using `memory_search`.

### Step 4: Start Using

Ask Claude directly:

```
"Search for authentication patterns in my codebase"
"What's the decision about how we handle sessions?"
"Show me recent changes to the payment service"
"Add a new API endpoint following our patterns"
```

Claude will automatically use Fold tools to get the information.

---

## Available Tools

`tools/list` returns the tools your token can use. A read-only token gets `setup`, `project_list`, `project_stats`, `memory_search`, `memory_list`, `memory_context` and `file_read`; calling any other tool returns "Permission denied: This API token is read-only".

### 0. Onboarding

#### `setup`

Configure Fold for a project. Call this once when first connecting an agent to Fold (i.e. when the agent's instructions file does not yet contain a Fold section). Returns a configuration template with semantic search setup, session memory workflows, and project stats.

**Parameters:**
- `project` (optional) - Project ID or slug. If provided, the response includes project-specific stats and tailored instructions.

**Usage:**
```
Claude: "fold setup"
→ setup()

Claude: "fold setup for my-app"
→ setup(project="my-app")
```

After the generated sections are added to the agent instructions file (CLAUDE.md, .cursorrules, etc.), the `setup` tool does not need to be called again. The Fold section in the file serves as the marker that onboarding is complete.

---

### 1. Project Management

#### `project_list`

List all projects your token can access.

**Parameters:** None

**Response Example:**
```json
{
  "projects": [
    {
      "id": "proj_abc123",
      "slug": "my-app",
      "name": "My Application",
      "description": "Main application",
      "created_at": "2026-01-15T10:00:00Z"
    }
  ]
}
```

**Usage:**
```
Claude: "What projects do you have?"
```

---

#### `project_stats`

Get statistics for a project including memory counts, vector counts, and indexing status.

**Parameters:**
- `project` (required) - Project ID or slug

**Response Example:**
```json
{
  "project_id": "proj_abc123",
  "memory_count": 5432,
  "vector_count": 5430,
  "last_indexed": "2026-02-03T14:22:00Z"
}
```

**Usage:**
```
Claude: "How many memories are in my-app?"
```

---

#### `github_project_create`

Create a project from a GitHub repository URL. Resolves the owner, repo, and branch automatically. Accepts either a manual access token or a `connected_account_id` from `list_connections`.

> **Confirm the branch first.** Repositories may use `main`, `master`, `develop`, or another default. Use `list_branches` to check, and ask the user to confirm which branch to index before creating the project. Pass it as the `branch` parameter.

**Parameters:**
- `repo_url` (required) - Full GitHub URL, e.g. `https://github.com/acme/backend`
- `name` (required) - Display name for the project
- `description` (optional) - Project description
- `branch` (optional) - Branch to index (defaults to repository default branch)
- `access_token` (optional) - GitHub personal access token (manual)
- `connected_account_id` (optional) - ID of a connected GitHub account (from `list_connections`)

If neither `access_token` nor `connected_account_id` is provided, the repo must be public.

**Response Example:**
```json
{
  "id": "proj_xyz789",
  "slug": "backend",
  "name": "Backend",
  "provider": "github",
  "remote_owner": "acme",
  "remote_repo": "backend",
  "created_at": "2026-02-09T12:00:00Z"
}
```

**Usage:**
```
Claude: "Add the acme/backend repo from GitHub"

Internally:
1. list_connections(provider="github")
   → Gets connected GitHub accounts
2. github_project_create(repo_url="https://github.com/acme/backend", name="Backend", connected_account_id="abc123")
   → Creates the project using the connected account's token
```

---

#### `list_connections`

List the authenticated user's connected GitHub and GitLab accounts. Use this before `github_project_create` to find an account to authenticate with.

**Parameters:**
- `provider` (optional) -Filter by provider: `github` or `gitlab`

**Response Example:**
```json
{
  "connections": [
    {
      "id": "a1b2c3d4",
      "provider": "github",
      "username": "octocat",
      "scopes": "read:user user:email repo",
      "created_at": "2026-02-09T10:00:00Z"
    }
  ]
}
```

**Usage:**
```
Claude: "What GitHub accounts are connected?"
→ list_connections(provider="github")
```

---

### 2. Memory Search and Retrieval

#### `memory_search`

Search memories using semantic similarity. **This is the primary tool for finding relevant context.**

> **Important:** Use natural language descriptions, not keyword-style queries. The query is embedded and compared against stored memory embeddings. The more descriptive and context-rich your query, the better the results.

**Parameters:**
- `project` (required) - Project ID or slug
- `query` (required) - Natural language search query
- `source` (optional) - Filter by source: `agent`, `file`, or `git`
- `limit` (optional, default: 10) - Maximum results
- `min_score` (optional, default: 0.65) - Minimum similarity score (0-1)

**Good queries:**
- "authentication flow for user login"
- "how the API handles error responses"
- "database migration patterns we use"
- "the decision about caching strategy"

**Avoid:**
- "auth" (too vague)
- "error" (too broad)
- "cache redis" (keyword-style)

**Response Example:**
```json
{
  "results": [
    {
      "id": "aBcD123456789abc",
      "title": "Authentication Service",
      "type": "codebase",
      "source": "file",
      "score": 0.92,
      "content": "Full content of the memory...",
      "file_path": "src/auth/service.ts",
      "created_at": "2026-02-03T10:30:00Z"
    }
  ]
}
```

**Usage:**
```
Claude: "How do we handle authentication?"
→ memory_search(project="my-app", query="How do we handle authentication?")
```

---

#### `memory_list`

List memories with optional filters. Useful for browsing what exists in a project.

**Parameters:**
- `project` (required) - Project ID or slug
- `tags` (optional) - Array of tags to filter by (AND logic - memory must have ALL tags)
- `author` (optional) - Filter by author
- `limit` (optional, default: 20) - Maximum results

**Response Example:**
```json
{
  "memories": [
    {
      "id": "aBcD123456789abc",
      "title": "Authentication Service",
      "type": "codebase",
      "source": "file",
      "file_path": "src/auth/service.ts",
      "tags": ["auth", "typescript"],
      "content": "Full content...",
      "created_at": "2026-02-03T10:30:00Z"
    }
  ]
}
```

**Usage:**
```
Claude: "Show me all memories tagged with 'auth' and 'backend'"
→ memory_list(project="my-app", tags=["auth", "backend"])
```

---

#### `memory_context`

Get holographic context around a memory - its related memories (via explicit links) and similar memories (via semantic similarity).

**Parameters:**
- `project` (required) - Project ID or slug
- `memory_id` (required) - Memory ID to get context for
- `depth` (optional, default: 1) - Link traversal depth (1-3)

**Response Example:**
```json
{
  "memory": {
    "id": "aBcD123456789abc",
    "title": "Authentication Service",
    "type": "codebase",
    "content": "Full content..."
  },
  "related": [
    {
      "id": "f0123456789abcde",
      "title": "Use JWT for authentication",
      "type": "decision",
      "link_type": "implements",
      "content": "We chose JWT because..."
    }
  ],
  "similar": [
    {
      "id": "c1234d5678e9f0g1",
      "title": "OAuth Integration",
      "type": "codebase",
      "score": 0.81,
      "content": "OAuth implementation..."
    }
  ]
}
```

**Note:** Related and similar results are deduplicated - if a memory appears in `related`, it won't appear in `similar`.

**Usage:**
```
Claude: "What context exists around the auth service?"
→ memory_context(project="my-app", memory_id="aBcD123456789abc", depth=2)
```

---

### 3. Memory Management

#### `memory_add`

Add a new memory to a project. Use this to persist knowledge, decisions, context, or any information that should be recalled later.

**Parameters:**
- `project` (required) - Project ID or slug
- `content` (required) - Memory content (the full text to remember)
- `title` (optional) - Short descriptive title
- `tags` (optional) - Array of tags for categorisation
- `author` (optional) - Who created this memory (e.g. 'claude', 'user')
- `slug` (optional) - Unique slug; using the same slug again updates the existing memory

**Usage:**
```
Claude: "Remember that we decided to use JWT for authentication"
-> memory_add(project="my-app", content="We decided to use JWT...", title="JWT auth decision", tags=["decision", "auth"])
```

---

#### `memory_update`

Update an existing memory. Only memories with source 'agent' can be updated via MCP.

**Parameters:**
- `project` (required) - Project ID or slug
- `memory_id` (required) - ID of the memory to update
- `content` (optional) - New content
- `title` (optional) - New title
- `tags` (optional) - New tags (replaces existing)

---

#### `memory_delete`

Delete an agent memory. Only memories with source 'agent' can be deleted via MCP. File and git memories are managed by the indexer.

**Parameters:**
- `project` (required) - Project ID or slug
- `memory_id` (required) - ID of the memory to delete

---

### 4. Account Management

#### `list_connections`

List the authenticated user's connected GitHub or GitLab accounts (returns connection IDs and usernames without exposing tokens).

**Parameters:**
- `provider` (optional) - Filter by provider: `github` or `gitlab`

> **GitLab is not fully supported yet.** From 0.6.4, Fold refuses repository and branch lists, commit sync and commit history for GitLab, and says so. Do not use a self-hosted GitLab with it. On 0.6.3 and earlier, do not connect a GitLab account or add a GitLab project or token. If you connected a GitLab account, added a GitLab project or token, or signed in to Fold with GitLab on 0.6.3 or earlier, replace that GitLab token: it may have been sent to another service.

Linking a new GitHub or GitLab account requires a signed-in browser session in the Fold web UI (`GET /auth/connect/:provider` refuses API tokens and MCP does not expose a connect tool).

---

## Common Workflows

### 1. Search and Get Context

Get comprehensive information about a topic:

```
Claude: "How do we validate JWTs?"

Internally:
1. memory_search(project, "How do we validate JWTs?")
   → Gets auth service code
2. memory_context(project, auth_service_id)
   → Gets related decisions, patterns
3. Returns: Complete understanding
```

### 2. Find Related Implementations

Find similar code patterns:

```
Claude: "Show me how we handle timeouts elsewhere"

Internally:
1. memory_search(project, "timeout handling patterns")
2. memory_context(project, each_result)
   → Gets all related patterns
3. Returns: All timeout implementations
```

### 3. Build on Patterns

Create new code following existing patterns:

```
Claude: "Add a new API endpoint following our patterns"

Internally:
1. memory_search(project, "API endpoint implementation patterns")
2. memory_context(project, endpoint_memory)
   → Gets architecture, conventions, decisions
3. Generates: Code matching your patterns
```

### 4. Browse by Tags

Find memories by category:

```
Claude: "Show me all backend security decisions"

Internally:
1. memory_list(project, tags=["backend", "security"])
   → Gets all memories with both tags
2. Returns: Filtered list
```

### 5. Add a GitHub Project via Connected Account

Create a project from a GitHub repo using a linked account:

```
Claude: "Add the acme/backend repo from GitHub"

Internally:
1. list_connections(provider="github")
   → Gets connected GitHub accounts [{id: "abc", username: "octocat"}]
2. Pick the appropriate account (or ask the user if multiple)
3. list_branches(connected_account_id="abc", owner="acme", repo="backend")
   → Gets available branches, confirm with user which to index
4. github_project_create(
     repo_url="https://github.com/acme/backend",
     name="Backend",
     branch="main",
     connected_account_id="abc"
   )
   → Creates the project, clones and indexes the repo
```

Always confirm the branch with the user before step 4. Repositories may use `main`, `master`, `develop`, or another default.

If no connected accounts exist, the agent can fall back to asking the user for a personal access token and pass it via `access_token` instead.

---

## Search Tips

### 1. Use Descriptive Natural Language

The search uses semantic embeddings. Describe what you're looking for as if explaining to a colleague.

**Instead of:** `auth jwt`
**Use:** "How does the authentication service validate JWT tokens?"

**Instead of:** `error handling`
**Use:** "How do we handle and report errors in API responses?"

### 2. Be Specific About Context

Include relevant context in your query:

**Instead of:** `database`
**Use:** "Database connection pooling configuration for PostgreSQL"

### 3. Use min_score to Control Precision

- `min_score: 0.65` (default) - Good balance of relevance
- `min_score: 0.75` - Higher precision, fewer but more relevant results
- `min_score: 0.5` - More permissive, may include loosely related content

### 4. Filter by Source When Appropriate

- `source: "file"` - Find code implementations
- `source: "agent"` - Find AI-generated notes and sessions
- `source: "git"` - Find commit-related memories

### 5. Use Tags for Categorical Filtering

Tags use AND logic - the memory must have ALL specified tags:

```
memory_list(project, tags=["auth", "backend"])
→ Only memories tagged with BOTH "auth" AND "backend"
```

---

## Error Handling

MCP tools return structured errors:

```json
{
  "error": {
    "code": "NOT_FOUND",
    "message": "Memory not found",
    "details": {
      "memory_id": "xyz123"
    }
  }
}
```

**Common Errors:**

| Code | Meaning | Solution |
|------|---------|----------|
| `PROJECT_NOT_FOUND` | Project doesn't exist | Check project slug |
| `MEMORY_NOT_FOUND` | Memory doesn't exist | Check memory ID |
| `INVALID_TOKEN` | Token expired or invalid | Regenerate API token |
| `RATE_LIMITED` | Too many requests | Retry after delay |
| `SERVICE_UNAVAILABLE` | Fold server down | Check server status |

---

## Troubleshooting

### Search returns no results

1. **Try more descriptive queries** - Use natural language, not keywords
2. **Lower the min_score** - Try `min_score: 0.5` to see if results exist
3. **Use memory_list** - Browse what exists in the project
4. **Check the project** - Ensure you're querying the right project slug

### "Permission denied" errors

Your user lacks write access to the project, or the token is read-only or limited to other projects. A project the token cannot reach is reported as "Project not found". Limits cannot be changed on an existing token, so create a new one.

### Rate limiting

Fold limits API calls per token. Retry after the `Retry-After` header duration.

### Something else not working?

If you encounter a bug or unexpected behaviour, file an issue:
- Backend problems: [1p-dev/fold-community](https://github.com/1p-dev/fold-community/issues)
- Frontend problems: [1p-dev/fold-community-ui](https://github.com/1p-dev/fold-community-ui/issues)

AI agents should do the same. If a tool call fails in a way that looks like a bug (not a configuration error), use `gh issue create` to report it with the error details.

---

## Advanced: MCP Protocol Details

If you're implementing a custom MCP client:

### Request Format

```json
{
  "jsonrpc": "2.0",
  "id": "unique-request-id",
  "method": "tools/call",
  "params": {
    "name": "memory_search",
    "arguments": {
      "project": "my-app",
      "query": "How do we handle authentication?"
    }
  }
}
```

### Response Format

```json
{
  "jsonrpc": "2.0",
  "id": "unique-request-id",
  "result": {
    "content": [
      {
        "type": "text",
        "text": "JSON results"
      }
    ]
  }
}
```

### Available Methods

- `initialize` - Initialise the connection
- `tools/list` - List available tools
- `tools/call` - Execute a tool

### Endpoint

```
POST /mcp
Authorization: Bearer fold_YOUR_TOKEN
Content-Type: application/json
```
