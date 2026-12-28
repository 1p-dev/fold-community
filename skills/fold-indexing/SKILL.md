---
name: fold-indexing
description: "Trigger and monitor indexing jobs in Fold. Use when the user wants to reindex a project, watch indexing progress, diagnose stuck/failed jobs, configure the file watcher, or understand the indexing pipeline. Trigger on 'reindex fold', 'fold indexing stuck', 'fold not picking up changes', 'fold job failed', 'fold file watcher', 'check indexing status'."
---

# Fold: Indexing

The indexer turns files into memories: it walks the project root, filters by include/exclude patterns, hashes each file, skips unchanged ones (DB-backed cache), calls the LLM to summarise, generates an embedding, and upserts into Qdrant + SQLite.

## Indexing pipeline at a glance

> **Fold 0.6.3 and earlier skip every folder named `packages` inside a project.** Nothing inside one is indexed, and no setting changes that. 0.6.4 and later index them, apart from installed dependencies.

1. **Discovery** — walk `root_path`, apply include/exclude patterns, skip `.fold/` and safety-ignored paths.
2. **Change detection** — content hash compared against DB. Unchanged files skip the LLM and embedding calls.
3. **Cutting into sections** — text at headings and paragraphs (at most 4,000 bytes a section), code at functions and classes (at most 11,000 bytes and 500 lines). Every line is in exactly one section.
4. **Summarisation** — LLM provider generates a short summary per section, then one for the file. When a file changes, sections whose text is still in it keep their summaries, so a small edit to a big file pays for the sections it touched and the file summary. The job log ends with `Section summary totals: kept=… summarised=…`.
5. **Embedding** — embedding provider produces a 768-dim vector.
6. **Storage** — memory row in SQLite, vector upserted into the project's Qdrant collection.
7. **Cancellation polling** — the worker checks the DB every 2 s for cancel requests, and every 10 files for cooperative stop.

Files larger than `INDEXING_MAX_FILE_BYTES` (default 25 MiB, or a project's `max_file_bytes` override) are skipped as `file_too_large`. Lowering the file cap keeps unchanged indexed files; only new or changed files over the cap are skipped. Empty files are skipped.

## Trigger a reindex

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/projects/$SLUG/reindex
```

Queues an `index_repo` job. Use this when:

- You've changed include/exclude patterns (though this auto-reindexes too).
- You suspect the index is stale or the cache is wrong.
- A previous job crashed and you want a clean retry.

Indexing jobs are **serialised per server** — only one project indexes at a time. This is an OOM-prevention measure. If another project is mid-index, the new job queues.

## Monitor progress

### Job list

```bash
# All jobs (admins see everything; users see their accessible projects)
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/status/jobs

# One project's jobs (v0.5.12+; accepts id or slug)
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/$SLUG/jobs
# Equivalent filter form (v0.5.12+)
curl -H "Authorization: Bearer $TOKEN" "http://localhost:8765/status/jobs?project=$SLUG"
```

Fields to watch: `status` (`pending`/`running`/`completed`/`failed`/`retry`/`cancelled`/`paused`), `progress` (percent), `processed_items`/`total_items`, `error`, `started_at`, `completed_at`.

Reindex jobs report live progress as files finish (older servers: every ~10 files from v0.5.23, `processed: 0` until completion before that). `processed_items` counts the files this job has checked, unchanged ones included, so a new job starts at 0 even on a fully indexed project; servers up to v0.6.4 started it at the number of files already indexed, which made a waiting job look finished. A job that resumes or retries keeps the highest count it reached. Server restarts are safe: re-queued jobs resume by skipping already-indexed files (content hash + index-format version). A restart-resumed job may carry `retry_count > 0`, which halves indexing concurrency — for long passes, cancel it and queue a fresh reindex. Note the reindex endpoint deduplicates against the existing active job, so cancel first.

### Job details and logs

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/status/jobs/$JOB_ID
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/status/jobs/$JOB_ID/logs
```

The logs endpoint returns the worker's per-job log lines (start, pull, scan, force mode, errors) — the first place to look for a stuck or failed job.

### SSE event stream (real-time)

```bash
curl -N -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/projects/$SLUG/events
```

Emits progress events as the worker processes batches. Good for UIs and for confirming the job is actually moving.

### Project health (rolls indexing state in)

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/$SLUG/health
```

Returns `healthy` / `degraded` / `unhealthy` plus an `issues` list. Issues include: missing root path, missing Qdrant collection, recent failed jobs, no successful index yet.

## Cancel a job

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/status/jobs/$JOB_ID/cancel
```

Cancellation is cooperative — the worker notices within ~2 s and stops between files.

## File watcher (local projects)

Local projects get an automatic `notify`-based file watcher. It debounces changes over 5 s and queues incremental `index_repo` jobs for the changed paths.

To check whether the watcher is active:

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/$SLUG/watcher
```

The watcher attaches automatically when the project loads. If it's not running:
- Confirm the project is local (`provider: local`).
- Confirm `root_path` exists and is readable.
- Restart the server to re-attach watchers — they only mount at startup or on project create.

## Webhook indexing (remote projects)

Webhooks from GitHub trigger indexing of just the changed files in a push. The job filters the changed-file list against include/exclude patterns. If a webhook fires but nothing indexes, it usually means the patterns excluded everything — check `fold-projects` for pattern config.

## Commit sync (git-history memories)

Remote projects can index their commit history as searchable memories (`source: git`, type `commit`):

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/projects/$SLUG/sync-commits
```

Queues a `sync_commits` job. How it works:

- The server keeps a **cursor** (the SHA of the newest commit indexed by the last sync) per project. The job pages through the remote's history from the head down until it reaches the cursor, so every commit is captured regardless of count — no 100-commit ceiling.
- The **first sync backfills the entire history** (paginated, 100 per request). Project creation queues this automatically.
- **A push to the tracked branch of a GitHub project queues a sync** of what is new, at most the newest 500 commits. If more than 500 are missing, the older ones wait for a sync without a limit: `POST /projects/$SLUG/sync-commits`. GitLab pushes don't queue one.
- An embedding outage pauses the job, and it resumes with the commits it had not reached.
- Each commit memory's content starts with a pointer block (full SHA, author, date, web link) followed by the complete commit message; embeddings use the message only. The title is `[shortsha] first line`.
- **Idempotent by construction**: memory IDs are deterministic from the SHA, and the `git_commits` row upserts on `(project, sha)`. Re-syncing never duplicates.
- Bot commits (dependabot, renovate, fold-meta-bot), merge commits, and empty messages are filtered out.
- The cursor only advances after a complete walk. `?limit=N` caps a run at the newest N commits; if older ones are left, the cursor stays where it was, and `?force=true` ignores the cursor and rewrites existing commit memories.
- `POST /projects/$SLUG/sync` queues this job and a `reindex_repo` job without `force`, which indexes new and changed files, removes deleted ones and skips the rest.

## Pull request analysis and backfill

GitHub `pull_request` webhooks record the PR row immediately and answer `202 Accepted`; for `opened` and `synchronize` events from trusted repository members (`OWNER`, `MEMBER`, `COLLABORATOR`), they queue a background `analyze_pull_request` job rather than running LLM diff analysis inline. External contributor PRs wait until merge (`closed` with `merged=true`) before being analyzed and indexed. Later PR events (`edited`, `ready_for_review`, `closed`) preserve stored analysis and `memory_id`, and `closed`/`edited` refresh the PR memory's state/title/merged metadata without calling the LLM.

Each analyzed PR is stored as a searchable memory (`source: git`, type `pr`) with a deterministic ID (`pr/<number>`), linked from `git_pull_requests.memory_id` and linked to modified file memories.

To backfill missed pull requests (for example merged or closed PRs that never received a new webhook event):

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/projects/$SLUG/sync-pull-requests
```

Optional query parameters:
- `?limit=N` — cap how many PRs to analyze in this run (default `200`, server maximum `1000`).
- `?state=all|open|closed` — GitHub PR state filter (default `all`).
- `?force=true` — re-analyze PRs that already have a linked memory.
- `?db_only=true` — backfill only PR rows already recorded in `git_pull_requests`.
- `?pr_numbers=12,34` — backfill specific PR numbers.

Unmerged PRs from non-member authors are skipped during backfill as well.

## Retry behaviour

Failed jobs retry with **halved concurrency** (min 1) and exponential backoff. After repeated failures the job is marked `failed` and the worker moves on. Indexing OOMs trigger the same backoff path — the worker doesn't crash-loop.

## Provider protection (v0.5.25+)

Three layers keep a struggling LLM provider from wrecking a pass:

1. **Per-call retries** — provider 5xx/429/timeouts retry up to 6 times with doubling backoff (~15s of patience per call).
2. **Slowdown mode** — five final LLM failures within 60s trip a throttle: indexing pauses 60s, then runs at 50% speed for 10 minutes (re-trips if errors continue). Shared across all concurrent jobs. Log markers: `SLOWDOWN: high LLM error rate` on entry, `SLOWDOWN ended` on exit — `docker logs fold | grep SLOWDOWN`.
3. **Wait-for-recovery** — if the provider goes fully unavailable mid-pass, files wait (5s polls, 5 min patience) instead of fail-fasting the rest of the walk.

Individual file failures are tagged `CHUNK_FAIL` in the logs and are retried on the project's next pass.

Defence in depth (in case you see odd failures):
- tree-sitter chunker has size and time limits per file
- LLM/embedding responses are capped
- RSS memory is profiled per file; high-watermark files are flagged in logs
- A single project never blocks another forever — jobs are serialised, not stuck

## Forcing a full reindex (ignoring cache)

Pattern changes auto-trigger a fresh walk, but the content-hash cache still skips unchanged files. From v0.5.12 the reindex endpoint accepts a `force` flag that bypasses change detection and re-summarises every file (use after chunker or summariser changes):

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"force": true}' \
  http://localhost:8765/projects/$SLUG/reindex
```

This re-runs the full LLM summarisation for the whole project — expensive on big repos, so confirm with the user before triggering it. On older versions the only path is to delete and recreate the project.

**The web UI's Reindex button sends `force: true`** (fold-ui ≥ 0.5.9) — a click there is a deliberate full rebuild, warned about in its confirm dialog. Programmatic `POST /reindex` without a body stays incremental; never assume the two are equivalent.

Force also bypasses index-format version stamps, so it doubles as the "reset this project's index completely" action: every file re-chunked and re-summarised under the current format, with orphan cleanup at the end of the pass. On remote projects a force reindex additionally resets the commit-sync cursor and queues a full commit history re-sync, so git-history memories are rebuilt alongside files.

## Common stuck-job patterns

- **Job stays `queued`** — another project is mid-index, or the worker is offline. Check `/health`.
- **Job runs but `progress` doesn't advance** — provider is failing (rate limit, bad key, network). Check `fold-providers` and `fold-troubleshooting`.
- **Job completes but search returns nothing** — Qdrant collection missing or dimension mismatch. Check `fold-troubleshooting`.
- **Job completes but webhook never fires** — webhook not registered. Check `fold-projects` webhook section.

For deeper diagnosis load `fold-troubleshooting`.
