---
name: using-fold
description: "Router for operating a Fold instance — the semantic knowledge / codebase indexing system. Use when an agent or operator needs to manage a running Fold server: indexing projects, searching memories, adding users, rotating API keys, configuring providers, or diagnosing health issues. Routes to the right fold-* sub-skill. Trigger on 'how do I use fold', 'fold setup', 'add a fold user', 'reindex in fold', 'fold not indexing', 'search the fold project', 'configure fold provider', 'fold token', etc."
---

# Using Fold

Fold is a semantic knowledge system: it indexes source files (and other content) into a SQLite + Qdrant store with LLM-generated summaries and 768-dim embeddings, then serves them via REST, MCP, and a UI.

This is the **router skill**. It tells you which `fold-*` sub-skill to load for the task at hand. Pick one and stop reading — every sub-skill is self-contained.

## What Fold gives you

- **Projects** — units of indexed content. A project is either **local** (a folder on disk) or **remote** (GitHub/GitLab repo). Each has its own Qdrant collection.
- **Memories** — chunks of indexed content with embeddings + LLM summaries. Search returns summaries; read the file for the full content.
- **Sources** — `file` (indexed source), `agent` (saved by agents), `git` (commit-derived).
- **Users, groups, API tokens** — for authenticating clients (other agents, the UI, MCP).
- **Providers** — pluggable embedding (Gemini, OpenAI, OpenRouter, Ollama) and LLM (OpenRouter, Anthropic, OpenAI, etc.) backends.
- **Job worker** — runs indexing, reindexing, webhook syncs, and file-watcher updates in the background.

## Default endpoints

- REST API: `http://localhost:8765` (no `/api` prefix — routes are on root)
- Health: `GET /health`
- MCP (JSON-RPC): `POST /mcp`
- UI: served by the `fold-ui` container/dev server
- Qdrant: `http://localhost:6334` (internal) / `:6333` (HTTP)
- DB: SQLite at `./data/fold.db`

Auth header on REST/MCP: `Authorization: Bearer fold_<prefix>_<secret>`

## Pick a sub-skill

| If the user wants to… | Load |
|---|---|
| Create, list, or configure a project (local/remote, include/exclude patterns, webhooks) | `fold-projects` |
| Trigger or monitor indexing, fix stuck jobs, set up the file watcher | `fold-indexing` |
| Search memories, query the codebase semantically, read indexed files | `fold-search` |
| Add or remove users, create/revoke API tokens, set the admin key, manage groups, configure OIDC | `fold-users-keys` |
| Configure embedding or LLM providers (API keys, models, priority, fallback) | `fold-providers` |
| Diagnose health failures, dimension mismatches, OOMs, DB locks, indexer crashes | `fold-troubleshooting` |

If the request straddles two areas (e.g. "reindexing is failing because Gemini key is wrong"), load both — they're short.

## When the user has no token yet

Before any REST/MCP work, the agent needs a bearer token. Two paths:

1. **`ADMIN_API_KEY` env var** — set on the server before boot, format `fold_<8-char-prefix>_<secret>`. Auto-provisions an admin user. Just use that key. See `fold-users-keys`.
2. **Bootstrap** — POST `/auth/bootstrap` with `ADMIN_BOOTSTRAP_TOKEN` to mint the first admin. One-time. See `fold-users-keys`.

## Two ways to talk to Fold

- **REST** — `curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/...`. See `docs/deployment.md` in this repo for the quick reference.
- **MCP** — JSON-RPC over `POST /mcp`. Tools include `memory_search`, `memory_list`, `memory_content`, `file_read`, `project_stats`, `project_relocate`, `setup`, `list_connections`, `connect_account`, `github_project_create`, `memory_add`, `memory_update`, `memory_delete`. Most agents should prefer MCP — it's narrower and safer.

## Where things live on the server

- Schema: `srv/crates/fold-core/schema.sql`
- DB file: `srv/data/fold.db`
- Start/stop scripts: `srv/start-server.ps1`, `srv/stop-server.ps1`
- Logs: written by the start script — path returned on startup
- Config: env vars (see `.env.example`); no separate config file

## Conventions across all sub-skills

- All examples assume `TOKEN=fold_xxx_yyy` is exported.
- All examples assume the server is on `localhost:8765`. Substitute `$FOLD_URL` if remote.
- Project identifiers can be either the UUID or the slug (e.g. `my-project`). The slug is human-friendlier and stable.
- Destructive actions (delete project, delete memory, drop collection) require explicit user confirmation — never assume.
