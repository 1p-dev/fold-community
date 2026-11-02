---
name: fold-search
description: "Search Fold memories semantically, read indexed files, get AI-ready context. Use when an agent needs to query a Fold-indexed codebase: 'where is X', 'how does Y work', 'find code that does Z'. Covers memory_search via MCP and REST, query writing tips, filtering by source/date/tags, reading full file content, and the context endpoint. Trigger on 'search fold', 'query fold', 'find code with fold', 'fold codebase search', 'fold context'."
---

# Fold: Search

Searching Fold well is the difference between an agent that flounders and one that nails the answer in two queries. The mechanics are simple; the query writing is where the gains live.

## Two entry points

- **MCP `memory_search`** — for agents. Preferred. Returns structured results with file paths and scores.
- **REST `POST /projects/$SLUG/memories/search`** — for scripts and the UI.

Both back onto the same engine: embed the query, find nearest neighbours in the project's Qdrant collection, filter by metadata, return.

## MCP — memory_search

```json
{
  "project": "my-project",
  "query": "how user authentication tokens are validated and refreshed",
  "limit": 10,
  "min_score": 0.4,
  "source": "file"
}
```

Parameters:

- `project` — slug or UUID. Required.
- `query` — natural-language description. Required. **Use descriptive phrases, not keywords.**
- `limit` — default 10.
- `min_score` — default 0.4. Below this is filtered out. Lower it to widen the net; raise it for precision.
- `source` — `file` | `agent` | `git`. Filter by where the memory came from.
- `created_after` / `created_before` / `updated_after` / `updated_before` — ISO 8601.

Results include: `id`, `title`, `content` (the **summary**, not the file), `file_path`, `line_start`/`line_end`, `score`, `source`, `created_at`, and (servers >= 0.5.20) `related_sections` — when several sections of one file match, the best hit stays top-level and up to five more nest under it. Don't dedupe results by `file_path` yourself; recurse into `related_sections`, each entry has its own line range.

## REST — memories/search

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "query": "how the indexer detects unchanged files and skips them",
    "limit": 10,
    "min_score": 0.4
  }' \
  http://localhost:8765/projects/$SLUG/memories/search
```

Same parameters as MCP.

## Writing good queries

The query is embedded, so it competes against memory summaries (which are LLM-written sentences). Match that register:

- **Good:** "React component that renders the settings page with form validation"
- **Bad:** "settings component"
- **Good:** "function that validates JWT tokens and checks expiration"
- **Bad:** "validateToken"

Searching by code identifier sometimes works (literal matches help), but searching by **what the code does** wins almost every time.

### Multi-angle searches

For a feature investigation, fire several queries in parallel — they're cheap:

- One for the UI layer ("page that lists projects with filters")
- One for the service/API layer ("HTTP handler for listing projects with permission checks")
- One for the data layer ("SQL query that fetches projects with member counts")

Three queries beat one broad one.

### Filtering by source

- `source=file` — indexed source files. Default for "find me code".
- `source=agent` — session memories written by agents (specs, decisions, post-mortems). Use for "why did we build this", "what was the plan".
- `source=git` — commit-derived memories with LLM summaries. Use for "when was X introduced".

## Read the full file

Search returns summaries. To get the actual content, use `file_read` (MCP) or read the local file via `file_path`:

```json
{
  "project": "my-project",
  "path": "crates/fold-core/src/services/permissions.rs",
  "offset": 45,
  "limit": 60,
  "numbered": true
}
```

Modes: `offset+limit`, `head: N`, `tail: N`. Max 5000 lines. Max 10 MB.

Only indexed files are served. A file the index skipped (such as `.env`), one it does not know, or one changed on disk since it was last indexed reads as not found until the next index pass.

This is the right pattern: **search for relevant files, then read them**. Don't try to extract the answer from summaries alone.

## memory_content (full original content)

For memories that aren't backed by a file (agent-saved, git commits), `memory_content` returns the full original text:

```json
{
  "project": "my-project",
  "memory_id": "<uuid>",
  "start_line": 1,
  "end_line": 100
}
```

## memory_context (related memories)

Once you have a relevant memory, find its neighbours:

```json
{
  "project": "my-project",
  "memory_id": "<uuid>",
  "depth": 1
}
```

Returns memories linked by content similarity. Useful for "show me everything around this concept".

## memory_list (no query, just browse)

For "what's been written recently" or "what does this author own":

```json
{
  "project": "my-project",
  "limit": 20,
  "sort_by": "updated_at",
  "sort_dir": "desc",
  "author": "developer",
  "tags": ["architecture"]
}
```

Tags are AND-filtered.

## /context — AI-ready bundle

For "give me everything relevant to this task as a compact context block":

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "task": "describe how the indexer handles file changes",
    "max_tokens": 4000
  }' \
  http://localhost:8765/projects/$SLUG/context
```

Returns a token-budgeted bundle of the most relevant memories formatted for direct LLM consumption. Use this when assembling a prompt; use `memory_search` when you want raw results.

## Search across multiple projects

There's no single endpoint that searches every project at once. Call `memory_search` once per project in parallel. For related projects, the parent CLAUDE.md should list them under "Related Fold projects" — use those slugs.

## When search fails

| Symptom | Try |
|---|---|
| No results | Lower `min_score` (try 0.25), broaden the query, check `fold-troubleshooting` for collection state |
| Wrong results | Tighten the query, raise `min_score`, add `source=file` filter |
| Stale results | Reindex (`fold-indexing`) |
| Out of date | Project never indexed since the last change — webhook or file watcher dead, see `fold-troubleshooting` |

## Cost notes

Each search call is one embedding + one Qdrant query. Cheap. Fire as many as you need.
