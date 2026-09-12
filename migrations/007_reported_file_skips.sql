-- Client-reported skipped files for the upload model (issue #44).
--
-- Where a client uploads content instead of pointing Fold at a directory,
-- only the client knows which files it chose not to send. It reports them
-- via POST /projects/:id/files/skipped and they join the indexer's skip
-- markers in the per-project index health report.
--
-- One row per (project, path); repeat reports update the row in place, so
-- a client can resend its full skip list on every sweep.
CREATE TABLE IF NOT EXISTS reported_file_skips (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    file_path TEXT NOT NULL,
    size_bytes INTEGER,
    reason TEXT NOT NULL,
    reported_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (project_id, file_path)
);
