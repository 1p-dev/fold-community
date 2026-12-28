---
name: fold-troubleshooting
description: "Diagnose Fold server, indexing, and search problems — health checks, common errors, log inspection. Use when something isn't working: server won't start, health check failing, indexing stuck, search returns nothing, db locked, dimension mismatch, OOM, container crash. Trigger on 'fold not working', 'fold health check failing', 'fold crashed', 'fold error', 'why isn't fold indexing', 'fold returning no results'."
---

# Fold: Troubleshooting

The flowchart for any Fold problem:

1. **Health check** — is the server up and dependencies reachable?
2. **Provider check** — can it talk to embeddings/LLM?
3. **Project health** — is the specific project's state OK?
4. **Job state** — are recent jobs failing?
5. **Logs** — what does the server actually say?

## Health check

```bash
curl http://localhost:8765/health
```

No auth needed. Returns:

```json
{
  "status": "healthy" | "degraded" | "unhealthy",
  "dependencies": {
    "database": { "status": "...", "latency_ms": ... },
    "qdrant":   { "status": "...", "latency_ms": ... },
    "embeddings": { "status": "...", "active_provider": "..." }
  },
  "jobs": { "running": N, "queued": N, "failed_recent": N }
}
```

For deeper status (uptime, version, metrics):

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/status
```

## Project health

```bash
curl -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/projects/$SLUG/health
```

Returns `healthy` / `degraded` / `unhealthy` plus an `issues` list. Each issue is human-readable: missing root path, missing collection, recent failed jobs, no index yet, clone failed, etc. **Read the issues list — it's usually pointing at the answer.**

## Common problems

### Server won't start

- **`error opening db`** — `DATABASE_PATH` not writable. In Docker the data dir must be owned by uid 999. Run `chown -R 999:999 ./data`.
- **`failed to connect to qdrant`** — Qdrant not running, or `QDRANT_URL` wrong. Start with `docker run -p 6333:6333 -p 6334:6334 -e QDRANT__TELEMETRY_DISABLED=true qdrant/qdrant`.
- **`invalid ADMIN_API_KEY format`** — must match `fold_<8-char-prefix>_<secret>`. Regenerate.
- **`port already in use`** — another server on 8765. Run `srv/stop-server.ps1` first.

### Indexing stuck

- All embedding providers down. Check `/providers/embedding`. See `fold-providers`.
- Another project is mid-index — jobs are serialised. Check `/projects/$SLUG/jobs` for status `queued`.
- The job is running but slow. Watch SSE: `curl -N -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/$SLUG/events`.
- Clone failed (remote project). Check the issues list on `/projects/$SLUG/health`.

### Search returns no results

- Qdrant collection missing. Health check will flag this. Fix: trigger reindex (`POST /projects/$SLUG/reindex`).
- Dimension mismatch — the collection has different dims than the current embedding provider. Logs show `dimension mismatch`. Fix: delete the collection (Qdrant API), reindex.
- Project has no successful index yet. Same fix: trigger reindex, wait.
- Query is too narrow. Try `min_score` lower (default 0.4) or rephrase as a richer description.

### `dimension mismatch`

All embeddings must be 768. If you changed embedding provider/model to one that returns a different size, every collection is now invalid.

```bash
# Drop the collection
curl -X DELETE http://localhost:6333/collections/fold_<project-slug>

# Reindex
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/projects/$SLUG/reindex
```

Or for OpenAI/OpenRouter: ensure the model supports the `dimensions=768` parameter — Fold sends it automatically, but not every model honours it.

### `database is locked` / `attempt to write a readonly database`

SQLite issue.

1. File permissions — container uid 999 must own the file.
2. WAL lock leftover from a crashed process. Stop the server, delete `*.db-shm` and `*.db-wal`, restart.
3. Multiple Fold processes pointing at the same DB. Only one allowed.

### Indexer OOM / crash loop

Fold has defence-in-depth (size limits, timeout limits, RSS profiling, exponential backoff, serialised projects) so this should be rare. If it does happen:

- Lower `JOB_MAX_CONCURRENT_INDEXING` (default 2) if several projects exceed
  the available memory when indexing together.
- Lower `INDEXING_CONCURRENCY` (default 4 global file slots). Try 2 or 1.
- Lower `CHUNK_SUMMARY_CONCURRENCY` (default 6 global LLM calls). A single
  project can use all slots, while concurrent projects share them.
- If changes are pushed through `POST /projects/:id/notify-changes`, set
  `FILE_WATCHER_ENABLED=false`. `FOLD_FILE_WATCHER_ENABLED=false` is also
  accepted for compatibility with prefixed deployment environments.
- For unusually tight containers, lower `SQLITE_CACHE_SIZE_KB` or
  `SQLITE_MMAP_SIZE_BYTES`. The defaults are 16000 KiB per connection and
  67108864 bytes respectively.
- Look at the failing file in logs — single oversized file or pathological AST. Add an exclude pattern for it.
- Check `/projects/$SLUG/jobs` for the `error` field — usually tells you what blew up.

When Fold detects a cgroup memory limit of 512 MiB or less, it automatically
selects these low-memory defaults. Explicit environment values still take
precedence:

```env
JOB_MAX_CONCURRENT_INDEXING=2
INDEXING_CONCURRENCY=4
CHUNK_SUMMARY_CONCURRENCY=6
SQLITE_MAX_CONNECTIONS=3
SQLITE_CACHE_SIZE_KB=8000
SQLITE_MMAP_SIZE_BYTES=33554432
```

The two indexing jobs share the four file slots and six summary-call slots.
This retains the previous four-file ceiling, adds modest LLM headroom and
prevents parallelism from multiplying per project or per file.

The file watcher remains independently controlled. Set either
`FILE_WATCHER_ENABLED=false` or `FOLD_FILE_WATCHER_ENABLED=false` when changes
are pushed through the notification endpoint.

### Webhook never fires

- Webhook not registered. Re-register: `POST /projects/$SLUG/webhook`.
- GitHub connection expired or token revoked. Reconnect from a signed-in browser session in the Fold UI.
- The connected account doesn't have admin rights on the repo. Webhooks need admin scope to register.

### MCP returns nothing / agent setup loops

- The agent config file (`CLAUDE.md`, etc.) doesn't have the Fold section. Run MCP `setup` once with the project slug — it returns instructions to add.
- The agent re-runs `setup` every session. That means it didn't actually update its config. Tell the user to add the Fold section manually using the setup output.

### Container healthcheck fails but server seems up

Qdrant image doesn't have `curl`. Use the bash TCP check in `docker-compose.yml`:

```yaml
healthcheck:
  test: ["CMD-SHELL", "timeout 2 bash -c '</dev/tcp/localhost/6333' || exit 1"]
```

## Reading logs

The start script returns the log path on startup. Tail it:

```powershell
Get-Content -Wait <log-path>
```

The default log level is `fold=info,tower_http=info`. For verbose troubleshooting logs, temporarily set `RUST_LOG=fold=debug,tower_http=debug`, then return to `info` — debug request logging can write API tokens (such as `?token=` query parameters) into the log.

Key log signals:

- `FOLD SERVER STARTED SUCCESSFULLY` — startup completed
- `provider <name> marked degraded` — fallback engaged
- `indexer cancelled` — cooperative stop
- `clone failed` — git access problem
- `dimension mismatch` — provider/collection drift
- `oom recovery: halving concurrency` — defence-in-depth kicking in

## Backup before risky fixes

Before deleting collections, recreating projects, or wiping the DB:

```bash
# SQLite
docker exec fold sqlite3 /data/fold.db ".backup /data/backup.db"
docker cp fold:/data/backup.db ./fold-backup-$(date +%Y%m%d).db

# Qdrant snapshot
curl -X POST http://localhost:6333/collections/fold_<slug>/snapshots
```

**Never run destructive operations (delete project, drop collection, wipe DB) without explicit user confirmation.**

## Restart playbook

When in doubt:

```powershell
cd d:\hh\git\g1\fold\srv
.\stop-server.ps1
.\start-server.ps1
```

Watch for `FOLD SERVER STARTED SUCCESSFULLY`. If it doesn't appear in 60 seconds, read the log.
