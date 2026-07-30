-- Per-project provider token accounting. Raw events are retained for at most seven days
-- so rolling ranges remain exact while daily health aggregates stay project-scoped.
CREATE TABLE IF NOT EXISTS project_token_usage_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    usage_kind TEXT NOT NULL CHECK (usage_kind IN ('llm', 'semantic')),
    input_tokens INTEGER NOT NULL CHECK (input_tokens >= 0),
    output_tokens INTEGER NOT NULL CHECK (output_tokens >= 0),
    total_tokens INTEGER NOT NULL CHECK (total_tokens >= 0),
    estimated INTEGER NOT NULL DEFAULT 0 CHECK (estimated IN (0, 1)),
    recorded_at INTEGER NOT NULL DEFAULT (CAST(strftime('%s', 'now') AS INTEGER) * 1000)
);

CREATE INDEX IF NOT EXISTS idx_project_token_usage_project_time
    ON project_token_usage_events(project_id, recorded_at);

CREATE INDEX IF NOT EXISTS idx_project_token_usage_recorded_at
    ON project_token_usage_events(recorded_at);
