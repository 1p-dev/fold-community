-- Attribute retained project usage events to their purpose and keep durable
-- totals for each background job after the seven-day event window expires.
ALTER TABLE project_token_usage_events
    ADD COLUMN operation_kind TEXT NOT NULL DEFAULT 'other'
    CHECK (operation_kind IN ('indexing', 'search', 'other'));

ALTER TABLE project_token_usage_events
    ADD COLUMN job_id TEXT REFERENCES jobs(id) ON DELETE SET NULL;

CREATE INDEX IF NOT EXISTS idx_project_token_usage_project_operation_time
    ON project_token_usage_events(project_id, operation_kind, recorded_at);

CREATE INDEX IF NOT EXISTS idx_project_token_usage_job
    ON project_token_usage_events(job_id);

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
