# Project Pause, Health and Token Usage API

This reference describes the per-project runtime control and observability API. It is intended for API clients, operators, and autonomous agents that need to control indexing spend or report project state without inspecting internal jobs.

Routes are served from the API root. There is no `/api` prefix.

## Endpoint summary

| Method | Endpoint | Required project authority | Purpose |
|---|---|---|---|
| `PUT` | `/projects/:id/pause` | Write | Pause project background work, optionally until a future time |
| `DELETE` | `/projects/:id/pause` | Write | Resume project background work |
| `GET` | `/projects/:id/health` | Read | Return fast, sanitised project health |
| `GET` | `/projects/:id/token-usage` | Read | Return per-project token usage grouped by UTC day |
| `GET` | `/projects/:id/jobs/:job_id/token-usage` | Read | Return the durable token total for one project job |

The `:id` path value can be the canonical project ID or the project slug. Fold resolves a slug to its canonical ID before applying token scope or membership checks.

## Authentication and project authority

Send a bearer token in the usual form:

```http
Authorization: Bearer <token>
```

Session-authenticated browser requests can use the same endpoints. If a request includes an explicit bearer token, that token is authoritative. Fold does not combine its identity or scope with a different browser session.

Effective project access is calculated as follows:

1. Resolve the supplied project ID or slug to the canonical project ID.
2. Check the API token's project scope, if the token has one.
3. Check the token owner's current direct or group-based project permission.
4. Use the intersection of token scope and current user permission.

This rule also applies to administrator-owned tokens. A project-scoped administrator token cannot use administrator authority outside its token scope.

| Project role | Health | Token usage | Pause or resume |
|---|---:|---:|---:|
| Administrator | Yes | Yes | Yes |
| Member | Yes | Yes | Yes |
| Viewer | Yes | Yes | No |
| No project access | No | No | No |

Access failures are deliberately asymmetric:

- A caller without read access, or whose token scope excludes the project, receives `404 Not Found`. This prevents project enumeration.
- A viewer who can read the project but attempts to pause or resume it receives `403 Forbidden`.
- A missing, invalid, expired, or revoked credential receives `401 Unauthorized`.

Malformed stored token scopes fail closed. A token created without `project_ids` is unrestricted relative to the owning user's live authority. A token created with them has the additional hard restriction described above. A read-only token cannot pause or resume a project, whatever its owner's role.

## What a project pause controls

A project pause controls queued and background project work. It covers the standard file-indexing and commit-indexing lanes, including work produced by sync requests, reindex requests, file notifications, repository webhooks, file watchers, relocation reconciliation, and commit synchronisation.

A pause does not:

- revoke access to the project;
- disable reads, semantic search, context requests, or memory APIs;
- cancel a running provider request in the middle of that request;
- resume a job that is separately blocked because a required capability is unavailable.

Synchronous project operations can still consume tokens while background work is paused. If a client needs a complete spending freeze, it must also stop making synchronous requests that invoke language or semantic services.

## Pause state model

The public pause object has three phases:

| Phase | Meaning |
|---|---|
| `active` | No effective project pause |
| `pausing` | A pause is active, but at least one running job is finishing its current safe unit |
| `paused` | The pause is active and no project job is currently running |

`pause.paused` is `true` in both `pausing` and `paused`. Clients that must know when token-consuming background work has stopped should wait for `phase: "paused"` rather than checking only the Boolean value.

The public API never exposes who requested the pause.

## Pause a project

### Request

```http
PUT /projects/:id/pause
```

The body is optional. Omit it, or send an empty object, for an indefinite pause:

```bash
curl -X PUT \
  -H "Authorization: Bearer <token>" \
  https://fold.example.com/projects/my-project/pause
```

```bash
curl -X PUT \
  -H "Authorization: Bearer <token>" \
  -H "Content-Type: application/json" \
  -d '{}' \
  https://fold.example.com/projects/my-project/pause
```

For automatic resume, supply a future RFC 3339 timestamp:

```bash
curl -X PUT \
  -H "Authorization: Bearer <token>" \
  -H "Content-Type: application/json" \
  -d '{"until":"2026-07-30T18:00:00Z"}' \
  https://fold.example.com/projects/my-project/pause
```

Request schema:

```json
{
  "until": "2026-07-30T18:00:00Z"
}
```

| Field | Type | Required | Rules |
|---|---|---:|---|
| `until` | RFC 3339 timestamp or `null` | No | Must be strictly in the future. Fold normalises it to UTC. |

Unknown request fields are rejected. A missing body, `{}`, and `{"until":null}` all request an indefinite pause.

### Response

The endpoint returns `200 OK`. A `pausing` response is successful and means that cooperative shutdown is still in progress.

```json
{
  "project_id": "8e2ed4df-c2e3-4c79-9a55-a4d593e0cd39",
  "pause": {
    "paused": true,
    "phase": "paused",
    "paused_at": "2026-07-30T16:15:24.120000000Z",
    "until": "2026-07-30T18:00:00Z",
    "automatic_resume": true,
    "deferred_work": {
      "files": false,
      "commits": false,
      "full_reindex": false,
      "full_commit_sync": false
    }
  },
  "description": "The project is paused."
}
```

If a job is still running, `pause.phase` is `pausing` and the description is:

```text
Pause requested. In-flight work will stop at the next safe processing boundary.
```

Repeating the same pause request is safe. It does not create duplicate work.

## Resume a project

### Request

```http
DELETE /projects/:id/pause
```

```bash
curl -X DELETE \
  -H "Authorization: Bearer <token>" \
  https://fold.example.com/projects/my-project/pause
```

There is no request body.

### Response

```json
{
  "project_id": "8e2ed4df-c2e3-4c79-9a55-a4d593e0cd39",
  "resumed_jobs": 1,
  "queued_jobs": 1,
  "description": "The project is active. Queued work can continue from its previous position."
}
```

| Field | Meaning |
|---|---|
| `resumed_jobs` | Existing jobs moved from project-paused state back to pending |
| `queued_jobs` | New jobs materialised from coalesced work that had no existing queue row |

An already active project can be resumed safely. The response normally contains zero for both counters.

Automatic resume uses the same materialisation rules. A worker checks due pauses independently of health polling, so clients do not need to call the health endpoint to trigger expiry. Pause state is durable across server restarts.

## Queue position and safe-boundary guarantees

Fold does not cancel or replace a project's queued work when the project is paused.

- Existing queued jobs retain their row, creation time, and relative queue position.
- Job claims exclude effectively paused projects.
- New file and commit signals are recorded as coalesced intent rather than additional runnable jobs.
- A full reindex request supersedes incremental file work in the same lane.
- A force request wins over a non-force request.
- Multiple commit limits coalesce to the largest requested limit. An unbounded request wins over bounded limits.
- If new work arrives while a lane is running, Fold schedules at most one successor after the current generation finishes.

Running work observes the pause at a safe unit boundary. Depending on the job, that boundary is between files, commits, pull-request enrichment units, summary calls, or other provider-backed items. A provider request that was already in flight is allowed to finish. Its tokens are recorded, its result is checkpointed where applicable, and the job then stops before starting the next unit.

Force reindex work, commit work, and generated summaries use durable checkpoints or stored result hashes so a pause and resume does not repeat completed provider work. Normal incremental indexing also retains its existing content-hash idempotency. Cancellation remains terminal and wins a race with a late pause or completion.

These guarantees apply to cooperative pause handling. They do not claim that an external provider call can be interrupted after it has left Fold.

## Deferred work fields

`pause.deferred_work` summarises work recorded after the last completed generation:

| Field | Meaning |
|---|---|
| `files` | File-lane work is pending |
| `commits` | Commit-lane work is pending |
| `full_reindex` | Pending file work includes a force reindex requirement |
| `full_commit_sync` | Pending commit work includes a forced full-history re-sync requirement |

These values are intent summaries, not queue lengths. Many file notifications can coalesce into one `files: true` value.

## Get project health

### Request

```http
GET /projects/:id/health
```

```bash
curl -H "Authorization: Bearer <token>" \
  https://fold.example.com/projects/my-project/health
```

The default response omits token usage. This is the preferred form for frequent polling.

When every credentialed LLM provider is deferred by an upstream `429` `Retry-After` response, Fold caps the deferral at **30 minutes** (1800 s) and reports `status: "llm_not_available"` with `description` (and the `errors.issues` entry) set to `"deferred until <RFC3339 UTC>, reason 429 (rate limited)"` for non-admin project members and restricted API tokens (project-scoped or read-only), without naming any provider. Unrestricted server admins receive `"deferred until <RFC3339 UTC>, reason 429 from <provider>"`. Rate-limit deferrals are held **in memory only** — restarting Fold or updating an LLM provider through the admin API clears them immediately.

### Response

```json
{
  "project": {
    "id": "8e2ed4df-c2e3-4c79-9a55-a4d593e0cd39",
    "slug": "my-project",
    "name": "My Project"
  },
  "status": "indexing_paused",
  "activity": "paused",
  "description": "Indexing is paused. Queued work will keep its position.",
  "pause": {
    "paused": true,
    "phase": "paused",
    "paused_at": "2026-07-30T16:15:24.120000000Z",
    "until": null,
    "automatic_resume": false,
    "deferred_work": {
      "files": true,
      "commits": false,
      "full_reindex": false,
      "full_commit_sync": false
    }
  },
  "queue": {
    "pending": 2,
    "running": 0,
    "retrying": 0,
    "paused": 1,
    "waiting": 3,
    "failed_last_24_hours": 0
  },
  "indexing": {
    "in_progress": false,
    "job_id": "35ff6445-15cd-43ad-b1f3-9713423e74b7",
    "processed_items": 87,
    "total_items": 240,
    "progress_percent": 36,
    "last_indexed_at": "2026-07-30T15:42:00Z",
    "token_usage": {
      "job_id": "35ff6445-15cd-43ad-b1f3-9713423e74b7",
      "project_id": "8e2ed4df-c2e3-4c79-9a55-a4d593e0cd39",
      "operation": "indexing",
      "input_tokens": 12400,
      "output_tokens": 2200,
      "total_tokens": 14600,
      "llm_tokens": 11900,
      "semantic_tokens": 2700,
      "indexing_tokens": 14600,
      "search_tokens": 0,
      "other_tokens": 0,
      "requests": 63,
      "estimated_requests": 4,
      "accuracy": "mixed",
      "updated_at": "2026-07-30T16:15:58Z"
    }
  },
  "errors": {
    "count_last_24_hours": 0,
    "last_error_at": null,
    "issues": [
      {
        "status": "indexing_paused",
        "description": "Indexing is paused. Queued work will keep its position."
      }
    ]
  },
  "checked_at": "2026-07-30T16:16:00Z"
}
```

The top-level `token_usage` field is absent, rather than `null`, unless the caller requests the daily range. `indexing.token_usage` is different: it is the cheap, durable running total for the selected queue job and is present whenever `indexing.job_id` is present.

### Queue fields

| Field | Meaning |
|---|---|
| `pending` | Jobs waiting for their first claim |
| `running` | Jobs currently owned by a worker |
| `retrying` | Jobs waiting for a retry |
| `paused` | Jobs paused at job level, including project-paused or capability-blocked jobs |
| `waiting` | Sum of `pending`, `retrying`, and `paused` |
| `failed_last_24_hours` | Terminal job failures completed during the previous 24 hours |

The `indexing.job_id` can identify a waiting job even when `indexing.in_progress` is `false`. `in_progress` is true only when at least one project job is running. Polling `indexing.token_usage` does not aggregate raw events. Fold reads one row keyed by the current job ID.

### Status keys

Clients should branch on `status`, not on the human-readable `description`.

| Status | Current description | Meaning |
|---|---|---|
| `ready` | The project is ready. | No active work or known blocker |
| `indexing` | The project is indexing. | At least one job is running |
| `waiting` | Indexing is waiting for queued work to start. | Work is pending, retrying, or job-paused |
| `indexing_pausing` | Indexing is stopping at the next safe processing boundary. | A project pause is active and work is still running |
| `indexing_paused` | Indexing is paused. Queued work will keep its position. | A project pause is active and no work is running |
| `llm_not_available` | The language service is unavailable, so indexing cannot continue. | No usable language capability is available |
| `semantic_not_available` | Semantic indexing is unavailable, so indexing cannot continue. | No usable semantic capability is available |
| `indexing_error` | Indexing stopped after an error. Check the project job logs for details. | A job failed during the previous 24 hours |

The primary status uses this precedence:

1. `indexing_pausing`
2. `indexing_paused`
3. `llm_not_available`
4. `semantic_not_available`
5. `indexing`
6. `waiting`
7. `indexing_error`
8. `ready`

The `errors.issues` array can contain more than one issue. For example, a paused project with no language capability reports `indexing_paused` as its primary status and includes both `indexing_paused` and `llm_not_available` issues.

### Activity keys

`activity` is a smaller state intended for UI treatment and workflow control:

| Activity | Meaning |
|---|---|
| `indexing` | Work is running |
| `waiting` | Work or a required capability is waiting |
| `pausing` | A requested pause is reaching a boundary |
| `paused` | The project pause is settled |
| `idle` | No active work or known blocker |
| `error` | No active work, but a recent failure exists |

### Sanitised errors and capability status

The health response is safe for ordinary project consumers:

- It does not return provider names, model names, credentials, raw provider error bodies, or absolute host paths.
- It does not return raw job errors (`last_index_job`, `last_reindex_job`, `heal_history` carry status and counts only).
- It reports recent failure counts, the last failure time, stable keys, consumer-facing descriptions, and sanitised per-file error classes on `index.unindexed_files.files[].error`.
- Provider availability is read from current in-memory service state. The health request does not make an outbound provider call.

Use the authorised job log endpoints when an operator needs full diagnostic details: unrestricted server admins see the full error and log text, while non-admin project members and restricted API tokens receive only the HTTP status code and a general reason without provider names, credentials, or raw upstream response bodies. Do not attempt to extract a provider identity from a health description.

### Index health (`index`)

The `index` block reports per-file indexing state derived from skip markers, client-reported skips, and recent jobs:

- `files_skipped` counts settled skips (`tiny_file`, `binary_file`, `no_chunks`, `file_too_large`, `unreadable`, `excluded_by_pattern`, and any unknown future reason). `unreadable` covers permission-denied or unopenable files; it is non-transient (`transient: false`), does not increment `files_failed`, does not degrade `index.verdict`, and is retried only when the file's mode, owner, size, mtime, Unix ctime, or server process identity changes.
- `files_failed` counts failed files (`index_failed`, plus client-reported `summary_failed` and `embedding_failed`). Indexer `index_failed` rows are marked `transient: true` and retried on the next pass.
- `unindexed_by_reason` groups counts across both skips and failures by exact reason string (`tiny_file`, `binary_file`, `no_chunks`, `file_too_large`, `unreadable`, `index_failed`, etc.).
- Each entry in `unindexed_files.files` carries `path`, `size`, `reason`, `failure_stage`, `error`, `transient`, `last_attempt`, `job_id`, and `origin`. `error` surfaces sanitised per-file error text (up to 500 characters) for `index_failed` and `unreadable` rows: a short error class for provider failures (for example `LLM provider returned 429` or `Embedding input rejected by provider`, never raw provider bodies, credentials, or host paths) and a project-relative filesystem message for `unreadable` rows (for example `Failed to open notes/secret.md: Permission denied (os error 13)`). Deliberate skips and client-reported rows report `error: null`. Job summaries (`last_index_job`, `last_reindex_job`, `heal_history`) carry no error text.
- `files_over_cap_kept` (and `over_cap_kept_files`) reports already-indexed files above the current `INDEXING_MAX_FILE_BYTES` or project `max_file_bytes` cap that were kept because their content has not changed. Lowering the file cap keeps unchanged indexed files; only new or changed files over the cap are skipped (`file_too_large`). Kept files remain counted in `files_indexed`, never count as unindexed, and do not degrade `index.verdict`.

## Include token usage in health

Use `include_usage=true` to add token usage to health:

```bash
curl -H "Authorization: Bearer <token>" \
  "https://fold.example.com/projects/my-project/health?include_usage=true&range=24h"
```

Supplying `range`, `from`, or `until` also implies `include_usage=true`, so this is valid:

```http
GET /projects/my-project/health?range=7d
```

Requesting the top-level daily usage adds one indexed database aggregation. Omit it from high-frequency health polling unless the caller needs the time range. The current job total under `indexing.token_usage` remains available in the default response.

## Get project token usage

### Request

```http
GET /projects/:id/token-usage
```

With no query parameters, the endpoint returns the rolling previous 24 hours:

```bash
curl -H "Authorization: Bearer <token>" \
  https://fold.example.com/projects/my-project/token-usage
```

Use a preset:

```bash
curl -H "Authorization: Bearer <token>" \
  "https://fold.example.com/projects/my-project/token-usage?range=7d"
```

Or use an explicit half-open range:

```bash
curl -H "Authorization: Bearer <token>" \
  "https://fold.example.com/projects/my-project/token-usage?from=2026-07-29T00%3A00%3A00Z&until=2026-07-30T00%3A00%3A00Z"
```

### Range rules

| Parameter | Type | Rules |
|---|---|---|
| `range` | `24h` or `7d` | Cannot be combined with `from` or `until` |
| `from` | RFC 3339 timestamp | Requires `until` |
| `until` | RFC 3339 timestamp | Requires `from`; cannot be in the future |

All ranges must meet these conditions:

- `from` is earlier than `until`;
- duration is no more than seven days;
- `from` is not older than the rolling seven-day retention boundary;
- values are interpreted as instants and grouped by UTC calendar date;
- the interval is half-open: `from <= recorded_at < until`.

Do not combine a preset and explicit bounds. URL-encode timestamps when a non-UTC offset contains a plus sign.

### Response

```json
{
  "from": "2026-07-29T00:00:00Z",
  "until": "2026-07-30T00:00:00Z",
  "totals": {
    "input_tokens": 18240,
    "output_tokens": 3160,
    "total_tokens": 21400,
    "llm_tokens": 17600,
    "semantic_tokens": 3800,
    "indexing_tokens": 19200,
    "search_tokens": 1400,
    "other_tokens": 800,
    "requests": 94,
    "estimated_requests": 7
  },
  "daily": [
    {
      "date": "2026-07-29",
      "input_tokens": 18240,
      "output_tokens": 3160,
      "total_tokens": 21400,
      "llm_tokens": 17600,
      "semantic_tokens": 3800,
      "indexing_tokens": 19200,
      "search_tokens": 1400,
      "other_tokens": 800,
      "requests": 94,
      "estimated_requests": 7
    }
  ]
}
```

The `daily` array is sparse. UTC dates with no usage are omitted rather than returned with zero counters. `totals` is the sum of every returned day after the exact range boundaries have been applied.

### Counter definitions

| Counter | Meaning |
|---|---|
| `input_tokens` | Prompt or embedded input tokens |
| `output_tokens` | Generated output tokens |
| `total_tokens` | Normalised `input_tokens + output_tokens` |
| `llm_tokens` | Total tokens used by language completion calls |
| `semantic_tokens` | Total tokens used by semantic embedding calls |
| `indexing_tokens` | Calls made while a file, reindex or commit job was creating semantic index data |
| `search_tokens` | Semantic calls made to execute searches |
| `other_tokens` | Other project-attributed language or semantic calls |
| `requests` | Successful, project-attributed provider calls |
| `estimated_requests` | Calls where at least one token component was estimated |

Provider and model identities are never returned in project token usage. Fold stores which LLM provider served each call for server admins, who read it from `GET /providers/llm/token-usage`.

### Measured and estimated usage

Fold records successful provider calls only. It prefers provider-reported input and output counts. When a provider supplies a consistent total with one missing component, Fold derives that component. Persisted `total_tokens` is always normalised to input plus output, even if a provider reports an inconsistent total.

When usable usage metadata is absent, Fold estimates one token per four UTF-8 bytes, rounded up. `estimated_requests` lets clients communicate that part of the result is approximate. Semantic calls normally have zero output tokens. A local hash embedding fallback does not create a semantic usage event.

Failed provider attempts are not recorded because they do not return usable usage metadata. A successful fallback provider call is recorded once against the canonical project. A successful response that later proves unusable for indexing is still counted because the provider consumed those tokens.

## Get one index job's token usage

Use the job endpoint when the client needs to know how many tokens were consumed while creating or updating an index:

```http
GET /projects/:id/jobs/:job_id/token-usage
```

```bash
curl -H "Authorization: Bearer <token>" \
  https://fold.example.com/projects/my-project/jobs/35ff6445-15cd-43ad-b1f3-9713423e74b7/token-usage
```

Response:

```json
{
  "job_id": "35ff6445-15cd-43ad-b1f3-9713423e74b7",
  "project_id": "8e2ed4df-c2e3-4c79-9a55-a4d593e0cd39",
  "operation": "indexing",
  "input_tokens": 12400,
  "output_tokens": 2200,
  "total_tokens": 14600,
  "llm_tokens": 11900,
  "semantic_tokens": 2700,
  "indexing_tokens": 14600,
  "search_tokens": 0,
  "other_tokens": 0,
  "requests": 63,
  "estimated_requests": 4,
  "accuracy": "mixed",
  "updated_at": "2026-07-30T16:15:58Z"
}
```

Fold updates this total after each successful provider call made by the job. It includes:

- chunk and file summaries;
- metadata or title generation performed as part of indexing;
- semantic embeddings for file summaries, chunks and imported Fold memories;
- semantic relationship searches and link suggestions triggered by indexing;
- repeated calls caused by an unusable model response;
- successful work completed before a pause, retry or restart.

The same job ID keeps its total across pause and resume. A retry of that job continues the same total. New index or reindex requests use a new job ID and therefore start a new total.

`accuracy` describes the source of the job total:

| Value | Meaning |
|---|---|
| `measured` | Every recorded request used provider-reported counts, or the job has not consumed tokens |
| `estimated` | Every recorded request required a deterministic estimate |
| `mixed` | The job contains both measured and estimated requests |

`operation` is `indexing` for file index, reindex, commit-history and commit-sync jobs. The endpoint can return `other` for a non-indexing job. A job that has not made a provider call returns zero counters.

The route uses the same project read authority as health and daily usage. Fold verifies both that the caller can read the project and that `job_id` belongs to that project. A job from another project is not returned.

### Scope and retention

Every usage event belongs to one canonical project ID. Queries always bind that project ID and cannot request several projects at once. There is no global or cross-project usage mode on these endpoints.

Daily usage is queryable for the rolling previous seven days. Fold purges older events at service startup, during periodic maintenance, and opportunistically after writes. The project and time range are indexed so the dedicated endpoint remains bounded.

Job totals are separate durable aggregates. They remain until the job or project is deleted, so the final cost of creating an index is still available after the seven-day event window. The default health request joins the selected queue job to this single aggregate row and does not scan the event table.

## Error responses

Typical application errors use this envelope:

```json
{
  "error": {
    "code": "VALIDATION_ERROR",
    "message": "Validation error: Token usage ranges cannot exceed seven days"
  }
}
```

| HTTP status | Typical code | When it occurs |
|---:|---|---|
| `400` | `VALIDATION_ERROR` | Invalid pause expiry, mixed range forms, missing bound, future range, or range outside retention |
| `401` | `UNAUTHENTICATED`, `INVALID_TOKEN`, `TOKEN_EXPIRED` | Missing or unusable credential |
| `403` | `FORBIDDEN` | A viewer attempts pause or resume |
| `404` | `NOT_FOUND` | Project does not exist, caller lacks read access, or token scope excludes it |
| `500` | `DATABASE_ERROR`, `INTERNAL_ERROR` | Unexpected server failure |

Treat error messages as diagnostic text. Branch on the HTTP status and error code.

## Recommended agent workflow

An agent that controls indexing spend should use this sequence:

1. Call `GET /projects/:id/health` without usage.
2. Call `PUT /projects/:id/pause`, with `until` if a timed maintenance window is known.
3. If the response phase is `pausing`, poll the default health endpoint until `pause.phase` is `paused`.
4. Stop making synchronous language or semantic requests if the goal is zero further project token spend.
5. Read `pause.deferred_work` to show that new work has been retained.
6. Resume explicitly with `DELETE /projects/:id/pause`, or allow the timed pause to expire.
7. Poll health until the expected `indexing`, `waiting`, or `ready` state appears.
8. Read `indexing.token_usage` while an index job is active.
9. Save `indexing.job_id`, then call its job token-usage endpoint when the run finishes.
10. Query the daily project usage separately at the reporting cadence required by the client.

Always preserve unknown future enum values in logs and render them as an unknown state rather than failing deserialisation. Display `description` to people, but use the stable enum fields for decisions.

## Client type reference

The following TypeScript types mirror the public response shape:

```ts
type ProjectActivity =
  | 'indexing'
  | 'waiting'
  | 'pausing'
  | 'paused'
  | 'idle'
  | 'error';

type ProjectHealthStatus =
  | 'ready'
  | 'indexing'
  | 'waiting'
  | 'indexing_pausing'
  | 'indexing_paused'
  | 'llm_not_available'
  | 'semantic_not_available'
  | 'indexing_error';

type ProjectPausePhase = 'active' | 'pausing' | 'paused';

interface ProjectDeferredWork {
  files: boolean;
  commits: boolean;
  full_reindex: boolean;
  full_commit_sync: boolean;
}

interface ProjectPauseDetails {
  paused: boolean;
  phase: ProjectPausePhase;
  paused_at: string | null;
  until: string | null;
  automatic_resume: boolean;
  deferred_work: ProjectDeferredWork;
}

interface ProjectTokenUsageTotals {
  input_tokens: number;
  output_tokens: number;
  total_tokens: number;
  llm_tokens: number;
  semantic_tokens: number;
  indexing_tokens: number;
  search_tokens: number;
  other_tokens: number;
  requests: number;
  estimated_requests: number;
}

type TokenUsageOperation = 'indexing' | 'search' | 'other';
type TokenUsageAccuracy = 'measured' | 'estimated' | 'mixed';

interface JobTokenUsage extends ProjectTokenUsageTotals {
  job_id: string;
  project_id: string;
  operation: TokenUsageOperation;
  accuracy: TokenUsageAccuracy;
  updated_at: string;
}

interface ProjectTokenUsageDay extends ProjectTokenUsageTotals {
  date: string;
}

interface ProjectTokenUsageRange {
  from: string;
  until: string;
  totals: ProjectTokenUsageTotals;
  daily: ProjectTokenUsageDay[];
}

interface ProjectHealthResponse {
  project: { id: string; slug: string; name: string };
  status: ProjectHealthStatus;
  activity: ProjectActivity;
  description: string;
  pause: ProjectPauseDetails;
  queue: {
    pending: number;
    running: number;
    retrying: number;
    paused: number;
    waiting: number;
    failed_last_24_hours: number;
  };
  indexing: {
    in_progress: boolean;
    job_id: string | null;
    processed_items: number | null;
    total_items: number | null;
    progress_percent: number | null;
    last_indexed_at: string | null;
    token_usage: JobTokenUsage | null;
  };
  errors: {
    count_last_24_hours: number;
    last_error_at: string | null;
    issues: Array<{
      status: ProjectHealthStatus;
      description: string;
    }>;
  };
  token_usage?: ProjectTokenUsageRange;
  checked_at: string;
}
```

## Performance guidance

- Use health without usage for frequent polling. It uses bounded, indexed database queries and current in-memory capability state.
- Read `indexing.token_usage` from that default response when a current job total is needed.
- Request usage only when the client displays or records usage.
- Use the job endpoint for the final cost of an index run. It reads one durable row and has no time-range aggregation.
- Prefer `range=24h` or `range=7d` when exact custom boundaries are unnecessary.
- Use `checked_at` to label response freshness.
- Do not poll pause or resume endpoints. They mutate state. Poll health after issuing one control request.
