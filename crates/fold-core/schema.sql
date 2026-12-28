-- Fold Simplified Database Schema
-- Loaded directly at startup (no migrations)
-- Holographic memory system with hash-based storage

-- ============================================================================
-- Projects (merged with repository - a project IS a repository)
-- ============================================================================
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,
    slug TEXT UNIQUE NOT NULL,
    name TEXT NOT NULL,
    description TEXT,

    -- Repository info (required)
    provider TEXT NOT NULL DEFAULT 'local',  -- 'github' | 'gitlab' | 'local'
    root_path TEXT NOT NULL,                 -- local path where fold/ lives

    -- Remote repo info (for github/gitlab providers)
    remote_owner TEXT,
    remote_repo TEXT,
    remote_branch TEXT DEFAULT 'main',
    access_token TEXT,
    connected_account_id TEXT,          -- linked connected account for token refresh
    webhook_id TEXT,
    webhook_secret TEXT,

    -- Indexing patterns
    index_patterns TEXT,              -- JSON array of glob patterns
    ignore_patterns TEXT,             -- JSON array of glob patterns

    -- Sync state
    last_sync TEXT,
    last_commit_sha TEXT,
    last_indexed_at TEXT,
    sync_cursor TEXT,

    -- Team
    team_members TEXT,                -- JSON array of usernames
    owner TEXT,

    -- Metadata
    metadata TEXT,                    -- JSON object

    -- Metadata repo sync config (for git-based memory storage)
    metadata_repo_enabled INTEGER NOT NULL DEFAULT 0,
    metadata_repo_mode TEXT,
    metadata_repo_provider TEXT,
    metadata_repo_owner TEXT,
    metadata_repo_name TEXT,
    metadata_repo_branch TEXT,
    metadata_repo_token TEXT,
    metadata_repo_source_id TEXT,
    metadata_repo_path_prefix TEXT,

    -- Algorithm config (per-project)
    ignored_commit_authors TEXT,      -- JSON array
    decay_strength_weight REAL,
    decay_half_life_days REAL,
    decay_strength_floor REAL,        -- recency curve floor (0=unbounded decay, 1=no decay)
    max_file_bytes INTEGER,           -- per-project index size cap (NULL = server default)

    -- LLM provider that pays for this project's calls (NULL = server default).
    -- No ON DELETE action: deleting a provider a project names must fail, never
    -- move the project onto another account.
    llm_provider_id TEXT REFERENCES llm_providers(id),

    -- Grouping
    project_group TEXT,               -- optional label for grouping projects

    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_projects_provider ON projects(provider);
CREATE INDEX IF NOT EXISTS idx_projects_name ON projects(name);
CREATE INDEX IF NOT EXISTS idx_projects_group ON projects(project_group);

-- Durable project execution control. A row is created lazily for each project.
-- Work generations coalesce changes while paused without growing the job queue.
CREATE TABLE IF NOT EXISTS project_runtime_state (
    project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    paused_at TEXT,
    paused_until TEXT,
    paused_by TEXT,
    pause_version INTEGER NOT NULL DEFAULT 0,
    file_generation INTEGER NOT NULL DEFAULT 0,
    file_completed_generation INTEGER NOT NULL DEFAULT 0,
    file_force_generation INTEGER NOT NULL DEFAULT 0,
    commit_generation INTEGER NOT NULL DEFAULT 0,
    commit_completed_generation INTEGER NOT NULL DEFAULT 0,
    commit_force_generation INTEGER NOT NULL DEFAULT 0,
    commit_limit INTEGER,
    commit_unbounded INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_project_runtime_pause_due
    ON project_runtime_state(paused_until)
    WHERE paused_at IS NOT NULL AND paused_until IS NOT NULL;

INSERT OR IGNORE INTO project_runtime_state (project_id)
SELECT id FROM projects;

-- ============================================================================
-- Memories (simplified - content stored in fold/)
-- ============================================================================
CREATE TABLE IF NOT EXISTS memories (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    slug TEXT,                        -- Human-readable slug for agent memories

    -- Type and source tracking
    type TEXT,                        -- 'codebase' | 'session' | 'spec' | etc.
    source TEXT,                      -- 'file' | 'agent' | 'git'

    -- Content (stored externally in fold/)
    content TEXT,
    content_hash TEXT,                -- SHA256 for change detection
    content_storage TEXT,             -- 'fold' | 'filesystem' | 'source_file'

    -- Metadata
    title TEXT,
    author TEXT,
    tags TEXT,                        -- JSON array
    keywords TEXT,                    -- JSON array - auto-extracted key terms
    context TEXT,                     -- Summary of domain/purpose

    -- For codebase type
    file_path TEXT,
    summary_file_path TEXT,            -- Path to generated summary file
    language TEXT,
    line_start INTEGER,
    line_end INTEGER,
    git_branch TEXT,
    git_commit_sha TEXT,

    -- Metadata repo sync tracking
    metadata_repo_synced_at TEXT,
    metadata_repo_commit_sha TEXT,
    metadata_repo_file_path TEXT,
    synced_from TEXT,                 -- 'fold' | 'github' | 'gitlab'

    -- For task type
    status TEXT,
    assignee TEXT,

    -- Custom metadata as JSON
    metadata TEXT,

    -- Usage tracking
    retrieval_count INTEGER DEFAULT 0,
    last_accessed TEXT,

    -- Timestamps
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_memories_project ON memories(project_id);
CREATE INDEX IF NOT EXISTS idx_memories_hash ON memories(content_hash);
CREATE INDEX IF NOT EXISTS idx_memories_file ON memories(project_id, file_path);
CREATE INDEX IF NOT EXISTS idx_memories_meta_content_hash
    ON memories(json_extract(metadata, '$.content_hash'));

-- ============================================================================
-- Client-reported skipped files (upload model, issue #44)
-- ============================================================================
-- Files a client chose not to upload, reported via
-- POST /projects/:id/files/skipped. They join the indexer's skip markers
-- in the per-project index health report. One row per (project, path);
-- repeat reports update the row in place.
CREATE TABLE IF NOT EXISTS reported_file_skips (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    file_path TEXT NOT NULL,
    size_bytes INTEGER,
    reason TEXT NOT NULL,
    reported_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (project_id, file_path)
);

-- ============================================================================
-- Per-project provider token usage (seven-day rolling retention)
-- ============================================================================
CREATE TABLE IF NOT EXISTS project_token_usage_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    usage_kind TEXT NOT NULL CHECK (usage_kind IN ('llm', 'semantic')),
    operation_kind TEXT NOT NULL DEFAULT 'other'
        CHECK (operation_kind IN ('indexing', 'search', 'other')),
    job_id TEXT REFERENCES jobs(id) ON DELETE SET NULL,
    llm_provider_id TEXT,             -- which LLM provider was paid (kept after the provider is deleted)
    input_tokens INTEGER NOT NULL CHECK (input_tokens >= 0),
    output_tokens INTEGER NOT NULL CHECK (output_tokens >= 0),
    total_tokens INTEGER NOT NULL CHECK (total_tokens >= 0),
    estimated INTEGER NOT NULL DEFAULT 0 CHECK (estimated IN (0, 1)),
    recorded_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s', 'now') AS INTEGER) * 1000)
);

CREATE INDEX IF NOT EXISTS idx_project_token_usage_project_time
    ON project_token_usage_events(project_id, recorded_at);
CREATE INDEX IF NOT EXISTS idx_project_token_usage_project_operation_time
    ON project_token_usage_events(project_id, operation_kind, recorded_at);
CREATE INDEX IF NOT EXISTS idx_project_token_usage_job
    ON project_token_usage_events(job_id);
CREATE INDEX IF NOT EXISTS idx_project_token_usage_recorded_at
    ON project_token_usage_events(recorded_at);

-- ============================================================================
-- Memory Links (for holographic context reconstruction)
-- ============================================================================
CREATE TABLE IF NOT EXISTS memory_links (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    source_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    target_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    link_type TEXT NOT NULL,          -- 'related' | 'references' | 'depends_on' | 'modifies'
    created_by TEXT NOT NULL DEFAULT 'system',  -- 'system' | 'user' | 'ai'
    confidence REAL,                  -- AI confidence score (0.0-1.0)
    context TEXT,                     -- Why this link exists
    change_type TEXT,                 -- For code changes: 'added' | 'modified' | 'deleted'
    additions INTEGER,                -- Lines added (for code changes)
    deletions INTEGER,                -- Lines deleted (for code changes)
    created_at TEXT NOT NULL DEFAULT (datetime('now')),

    UNIQUE(source_id, target_id, link_type)
);

CREATE INDEX IF NOT EXISTS idx_links_source ON memory_links(source_id);
CREATE INDEX IF NOT EXISTS idx_links_target ON memory_links(target_id);
CREATE INDEX IF NOT EXISTS idx_links_project_type ON memory_links(project_id, link_type);

-- ============================================================================
-- Jobs
-- ============================================================================
CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    type TEXT NOT NULL,               -- 'index_project' | 'sync_project' | 'reindex'
    status TEXT NOT NULL DEFAULT 'pending',
    project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,

    -- Progress
    total_items INTEGER,
    processed_items INTEGER DEFAULT 0,
    failed_items INTEGER NOT NULL DEFAULT 0,

    -- Job data
    payload TEXT,                     -- JSON payload
    result TEXT,                      -- JSON result

    -- Retry handling
    max_retries INTEGER,
    retry_count INTEGER,
    last_error TEXT,
    blocked_reason TEXT,              -- 'provider_unavailable' | 'project_paused'
    error TEXT,

    -- Scheduling
    priority INTEGER NOT NULL DEFAULT 0,
    scheduled_at TEXT,
    locked_at TEXT,
    locked_by TEXT,

    -- Timestamps
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    started_at TEXT,
    completed_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);
CREATE INDEX IF NOT EXISTS idx_jobs_project ON jobs(project_id);
CREATE INDEX IF NOT EXISTS idx_jobs_project_status ON jobs(project_id, status);
CREATE INDEX IF NOT EXISTS idx_jobs_project_status_completed_at
    ON jobs(project_id, status, completed_at);
-- Finds finished jobs past their retention age without reading the table.
CREATE INDEX IF NOT EXISTS idx_jobs_status_completed_at ON jobs(status, completed_at);
CREATE INDEX IF NOT EXISTS idx_jobs_priority ON jobs(priority, created_at);

-- Safe-boundary checkpoints let force jobs resume without repeating provider work.
CREATE TABLE IF NOT EXISTS job_item_checkpoints (
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    item_kind TEXT NOT NULL,
    item_key TEXT NOT NULL,
    input_hash TEXT NOT NULL,
    completed_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (job_id, item_kind, item_key, input_hash)
);

CREATE INDEX IF NOT EXISTS idx_job_item_checkpoints_job
    ON job_item_checkpoints(job_id);

-- Durable provider usage totals for a job. Unlike raw project usage events,
-- these rows remain for the lifetime of the job.
CREATE TABLE IF NOT EXISTS job_token_usage_totals (
    job_id TEXT PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    operation_kind TEXT NOT NULL
        CHECK (operation_kind IN ('indexing', 'search', 'other')),
    input_tokens INTEGER NOT NULL DEFAULT 0 CHECK (input_tokens >= 0),
    output_tokens INTEGER NOT NULL DEFAULT 0 CHECK (output_tokens >= 0),
    total_tokens INTEGER NOT NULL DEFAULT 0 CHECK (total_tokens >= 0),
    llm_tokens INTEGER NOT NULL DEFAULT 0 CHECK (llm_tokens >= 0),
    semantic_tokens INTEGER NOT NULL DEFAULT 0 CHECK (semantic_tokens >= 0),
    requests INTEGER NOT NULL DEFAULT 0 CHECK (requests >= 0),
    estimated_requests INTEGER NOT NULL DEFAULT 0 CHECK (estimated_requests >= 0),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_job_token_usage_project
    ON job_token_usage_totals(project_id, updated_at);

-- ============================================================================
-- Job Logs
-- ============================================================================
CREATE TABLE IF NOT EXISTS job_logs (
    id TEXT PRIMARY KEY,
    job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    level TEXT NOT NULL,              -- 'debug' | 'info' | 'warn' | 'error'
    message TEXT NOT NULL,
    metadata TEXT,                    -- JSON
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_job_logs_job ON job_logs(job_id);

-- ============================================================================
-- Users (OIDC)
-- ============================================================================
CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY,
    provider TEXT NOT NULL,          -- 'zitadel', 'google', 'github'
    subject TEXT NOT NULL,           -- 'sub' claim from OIDC
    email TEXT,
    display_name TEXT,
    avatar_url TEXT,
    role TEXT NOT NULL DEFAULT 'member',
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_login TEXT,

    UNIQUE(provider, subject)
);

CREATE INDEX IF NOT EXISTS idx_users_role ON users(role);

-- ============================================================================
-- Sessions
-- ============================================================================
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at);

-- ============================================================================
-- OAuth States (for OIDC flow)
-- ============================================================================
CREATE TABLE IF NOT EXISTS oauth_states (
    id TEXT PRIMARY KEY,
    state TEXT UNIQUE NOT NULL,
    provider TEXT NOT NULL,
    pkce_verifier TEXT,
    nonce TEXT,
    redirect_uri TEXT,
    connect_user_id TEXT,               -- If set, this is a "connect account" flow (not login)
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_oauth_states_state ON oauth_states(state);
CREATE INDEX IF NOT EXISTS idx_oauth_states_expires ON oauth_states(expires_at);

-- ============================================================================
-- API Tokens
-- ============================================================================
CREATE TABLE IF NOT EXISTS api_tokens (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    token_prefix TEXT NOT NULL,
    project_ids TEXT NOT NULL,        -- JSON array
    read_only INTEGER NOT NULL DEFAULT 0, -- 1 = the token can read but not change anything
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_used TEXT,
    expires_at TEXT,
    revoked_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_api_tokens_prefix ON api_tokens(token_prefix);
CREATE INDEX IF NOT EXISTS idx_api_tokens_user ON api_tokens(user_id);

-- ============================================================================
-- Groups
-- ============================================================================
CREATE TABLE IF NOT EXISTS groups (
    id TEXT PRIMARY KEY,
    name TEXT UNIQUE NOT NULL,
    description TEXT,
    is_system INTEGER NOT NULL DEFAULT 0,   -- 1 for protected system groups (admin)
    created_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_groups_name ON groups(name);
CREATE INDEX IF NOT EXISTS idx_groups_is_system ON groups(is_system);

-- ============================================================================
-- Group Members (many-to-many: users <-> groups)
-- ============================================================================
CREATE TABLE IF NOT EXISTS group_members (
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    added_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (group_id, user_id)
);

CREATE INDEX IF NOT EXISTS idx_group_members_user ON group_members(user_id);
CREATE INDEX IF NOT EXISTS idx_group_members_group ON group_members(group_id);

-- ============================================================================
-- Project Members (direct user project access)
-- ============================================================================
CREATE TABLE IF NOT EXISTS project_members (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    role TEXT NOT NULL DEFAULT 'viewer',    -- 'member' (read+write) or 'viewer' (read-only)
    added_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (user_id, project_id)
);

CREATE INDEX IF NOT EXISTS idx_project_members_user ON project_members(user_id);
CREATE INDEX IF NOT EXISTS idx_project_members_project ON project_members(project_id);

-- ============================================================================
-- Project Group Members (group-based project access)
-- ============================================================================
CREATE TABLE IF NOT EXISTS project_group_members (
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    role TEXT NOT NULL DEFAULT 'viewer',    -- 'member' (read+write) or 'viewer' (read-only)
    added_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (group_id, project_id)
);

CREATE INDEX IF NOT EXISTS idx_project_group_members_project ON project_group_members(project_id);
CREATE INDEX IF NOT EXISTS idx_project_group_members_group ON project_group_members(group_id);

-- ============================================================================
-- Auth Providers (dynamic OIDC configuration)
-- ============================================================================
CREATE TABLE IF NOT EXISTS auth_providers (
    id TEXT PRIMARY KEY,
    type TEXT NOT NULL,              -- 'oidc' | 'github'
    display_name TEXT NOT NULL,
    issuer TEXT,
    client_id TEXT NOT NULL,
    client_secret TEXT NOT NULL,
    scopes TEXT,                     -- Space-separated
    icon TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_auth_providers_enabled ON auth_providers(enabled);

-- ============================================================================
-- LLM Providers
-- ============================================================================
CREATE TABLE IF NOT EXISTS llm_providers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,        -- 'gemini' | 'openai' | 'anthropic' | 'openrouter' | 'claudecode'
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 0,
    auth_type TEXT NOT NULL DEFAULT 'api_key',  -- 'api_key' | 'oauth'
    api_key TEXT,
    oauth_client_id TEXT,
    oauth_client_secret TEXT,
    oauth_access_token TEXT,
    oauth_refresh_token TEXT,
    oauth_token_expires_at TEXT,
    oauth_scopes TEXT,
    config TEXT,                      -- JSON config
    projects_only INTEGER NOT NULL DEFAULT 0,   -- 1 = serves only projects that name it
    request_count INTEGER NOT NULL DEFAULT 0,
    token_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    last_error_at TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_used_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_llm_providers_name ON llm_providers(name);
CREATE INDEX IF NOT EXISTS idx_llm_providers_enabled ON llm_providers(enabled);

-- ============================================================================
-- Embedding Providers
-- ============================================================================
CREATE TABLE IF NOT EXISTS embedding_providers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,        -- 'gemini' | 'openai'
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 0,
    auth_type TEXT NOT NULL DEFAULT 'api_key',
    api_key TEXT,
    oauth_client_id TEXT,
    oauth_client_secret TEXT,
    oauth_access_token TEXT,
    oauth_refresh_token TEXT,
    oauth_token_expires_at TEXT,
    oauth_scopes TEXT,
    config TEXT,                      -- JSON config
    request_count INTEGER NOT NULL DEFAULT 0,
    token_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    last_error_at TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_used_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_embedding_providers_name ON embedding_providers(name);
CREATE INDEX IF NOT EXISTS idx_embedding_providers_enabled ON embedding_providers(enabled);

-- ============================================================================
-- Algorithm Configuration (per-project search tuning)
-- ============================================================================
CREATE TABLE IF NOT EXISTS algorithm_config (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL UNIQUE REFERENCES projects(id) ON DELETE CASCADE,
    strength_weight REAL NOT NULL DEFAULT 0.3,
    decay_half_life_days REAL NOT NULL DEFAULT 30.0,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_algorithm_config_project ON algorithm_config(project_id);

-- ============================================================================
-- Maintenance flags (run-once startup tasks record completion here)
-- ============================================================================
CREATE TABLE IF NOT EXISTS maintenance_flags (
    name TEXT PRIMARY KEY,
    completed_at TEXT NOT NULL DEFAULT (datetime('now'))
);

-- ============================================================================
-- Attachments (files attached to memories)
-- ============================================================================
CREATE TABLE IF NOT EXISTS attachments (
    id TEXT PRIMARY KEY,
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    filename TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    storage_path TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_attachments_memory ON attachments(memory_id);

-- ============================================================================
-- AI Sessions (agent working sessions)
-- ============================================================================
CREATE TABLE IF NOT EXISTS ai_sessions (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    task TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active',
    summary TEXT,
    next_steps TEXT,                  -- JSON array
    local_root TEXT,
    repository_id TEXT,
    agent_type TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    ended_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_ai_sessions_project ON ai_sessions(project_id);
CREATE INDEX IF NOT EXISTS idx_ai_sessions_status ON ai_sessions(status);

-- ============================================================================
-- AI Session Notes (notes during a session)
-- ============================================================================
CREATE TABLE IF NOT EXISTS ai_session_notes (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES ai_sessions(id) ON DELETE CASCADE,
    type TEXT NOT NULL,               -- 'decision' | 'blocker' | 'question' | 'progress' | 'finding'
    content TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_ai_session_notes_session ON ai_session_notes(session_id);

-- ============================================================================
-- Workspaces (local workspace mappings)
-- ============================================================================
CREATE TABLE IF NOT EXISTS workspaces (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    token_id TEXT NOT NULL,
    local_root TEXT NOT NULL,
    repository_id TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_workspaces_project ON workspaces(project_id);
CREATE INDEX IF NOT EXISTS idx_workspaces_local_root ON workspaces(local_root);

-- ============================================================================
-- Team Status (real-time team member status)
-- ============================================================================
CREATE TABLE IF NOT EXISTS team_status (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    username TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'idle',
    current_task TEXT,
    current_files TEXT,               -- JSON array
    last_seen TEXT NOT NULL DEFAULT (datetime('now')),
    session_start TEXT,

    UNIQUE(project_id, username)
);

CREATE INDEX IF NOT EXISTS idx_team_status_project ON team_status(project_id);

-- ============================================================================
-- Git Commits (indexed commits)
-- ============================================================================
CREATE TABLE IF NOT EXISTS git_commits (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    sha TEXT NOT NULL,
    message TEXT NOT NULL,
    author_name TEXT,
    author_email TEXT,
    files_changed TEXT,               -- JSON array
    insertions INTEGER,
    deletions INTEGER,
    committed_at TEXT NOT NULL,
    indexed_at TEXT NOT NULL DEFAULT (datetime('now')),
    summary_memory_id TEXT REFERENCES memories(id) ON DELETE SET NULL,

    UNIQUE(project_id, sha)
);

CREATE INDEX IF NOT EXISTS idx_git_commits_project ON git_commits(project_id);
CREATE INDEX IF NOT EXISTS idx_git_commits_sha ON git_commits(sha);
CREATE INDEX IF NOT EXISTS idx_git_commits_summary_memory ON git_commits(summary_memory_id);

-- ============================================================================
-- Git Pull Requests (indexed PRs)
-- ============================================================================
CREATE TABLE IF NOT EXISTS git_pull_requests (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    number INTEGER NOT NULL,
    title TEXT NOT NULL,
    description TEXT,
    state TEXT NOT NULL,
    author TEXT,
    source_branch TEXT,
    target_branch TEXT,
    created_at TEXT NOT NULL,
    merged_at TEXT,
    indexed_at TEXT NOT NULL DEFAULT (datetime('now')),
    memory_id TEXT REFERENCES memories(id) ON DELETE SET NULL,

    UNIQUE(project_id, number)
);

CREATE INDEX IF NOT EXISTS idx_git_pull_requests_project ON git_pull_requests(project_id);
CREATE INDEX IF NOT EXISTS idx_git_pull_requests_state ON git_pull_requests(state);
CREATE INDEX IF NOT EXISTS idx_git_pull_requests_memory ON git_pull_requests(memory_id);

-- ============================================================================
-- Provider OAuth States (for provider OAuth flows)
-- ============================================================================
CREATE TABLE IF NOT EXISTS provider_oauth_states (
    id TEXT PRIMARY KEY,
    state TEXT UNIQUE NOT NULL,
    provider_type TEXT NOT NULL,
    provider_name TEXT NOT NULL,
    pkce_verifier TEXT,
    redirect_uri TEXT,
    user_id TEXT REFERENCES users(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_provider_oauth_states_state ON provider_oauth_states(state);
CREATE INDEX IF NOT EXISTS idx_provider_oauth_states_expires ON provider_oauth_states(expires_at);

-- ============================================================================
-- Connected Accounts (OAuth tokens for GitHub/GitLab repo access)
-- ============================================================================
CREATE TABLE IF NOT EXISTS connected_accounts (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,             -- 'github' | 'gitlab'
    provider_user_id TEXT NOT NULL,     -- Provider's user ID (e.g., GitHub numeric ID)
    provider_username TEXT NOT NULL,    -- Provider's login name (e.g., 'octocat')
    access_token TEXT NOT NULL,
    refresh_token TEXT,                 -- GitHub App refresh token (ghr_)
    token_expires_at TEXT,              -- ISO 8601 datetime when access_token expires
    refresh_token_expires_at TEXT,      -- ISO 8601 datetime when refresh_token expires
    installation_id INTEGER,           -- GitHub App installation ID
    scopes TEXT,                        -- Space-separated OAuth scopes granted
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),

    UNIQUE(user_id, provider, provider_user_id)
);

CREATE INDEX IF NOT EXISTS idx_connected_accounts_user ON connected_accounts(user_id);
CREATE INDEX IF NOT EXISTS idx_connected_accounts_provider ON connected_accounts(user_id, provider);
