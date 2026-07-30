-- Durable per-project pause state and safe-boundary job checkpoints.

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

ALTER TABLE jobs ADD COLUMN blocked_reason TEXT;

CREATE INDEX IF NOT EXISTS idx_jobs_project_status ON jobs(project_id, status);
CREATE INDEX IF NOT EXISTS idx_jobs_project_status_completed_at
    ON jobs(project_id, status, completed_at);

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
