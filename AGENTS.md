# Fold -- Agent Deployment Guide

## Read this first

- This file is for everyone who works on this repo: any agent, any tool, any developer. Keep it true for all of them.
- Keep local information out of it: nothing about one person's machine, paths, accounts or team setup. That belongs in your own tool's settings or memory.
- Do not assume a tool. Some agents reading this will not have the tools others have.
- This repo is large enough that you must work with a memory and code search system, such as Fold, and not from reading files alone. If you have none, stop and tell your developer: it needs setting up before you work here.

This repo is medium or larger (more than 100 code files). Decided 19 November 2026; look again only if that clearly changes.

Fold is a semantic memory system for development teams and AI agents. It indexes codebases, stores decisions, and retrieves full context via natural language search. Built with Rust/Axum, Qdrant vectors, and SQLite metadata.

## IMPORTANT: Search With Fold, Not Grep

This codebase is indexed in Fold (backend slug `my-project`, UI slug `my-ui`). ALWAYS use Fold's semantic search (`memory_search`) to explore, locate, or understand code BEFORE reaching for grep or file scans:

- Fold returns ranked, summarised context across the whole codebase, plus session memories and commit history that grep cannot see.
- Descriptive queries work best ("how the indexer persists progress per file"), not keywords.
- Grep is acceptable only for exact-string lookups in a file you have already identified via Fold.
- If you catch yourself running several greps in a row, stop and ask Fold instead.

### Related Projects

- **[Fold UI](https://github.com/1p-dev/fold-ui)** -- React web interface for managing Fold. Required for human operators to manage projects, users, providers, and monitor jobs. Separate repository.
- **[Engram](https://github.com/1p-dev/fold-community)** -- Learning agent for AI memory. Gives agents structured, tiered memory (core/conscious/subconscious/short-term/archive) with hit tracking and automatic promotion. Sits on top of Fold as the active memory layer -- Fold handles infinite long-term semantic search, Engram handles what the agent actively remembers and forgets.

## Local development

On Windows, install LLVM so `lld-link` is available:

```powershell
winget install LLVM.LLVM
```

Use the server scripts from this repository to manage a local instance:

```powershell
.\start-server.ps1
.\stop-server.ps1
```

When calling the scripts from Bash, use `powershell.exe -NoProfile -ExecutionPolicy Bypass -File` with the script path. The start script runs in the background, reports its PID and log path, and waits for `FOLD SERVER STARTED SUCCESSFULLY`. The server listens on port 8765 by default.

Qdrant must be running before Fold. A local development instance can be started with:

```powershell
docker run -p 6333:6333 -p 6334:6334 qdrant/qdrant
```

Relevant server settings include `RUST_LOG`, `GOOGLE_API_KEY`, `DATABASE_PATH`, `QDRANT_URL`, and `FOLD_LOCAL_ROOTS` (the folders non-admin users may root local projects in; unset means only admins can create local projects). Never store their secret values in memory or source control.

## IMPORTANT: Avoid Cargo Builds

Cargo builds put serious load on the dev machine and take a long time. Do not run `cargo build` or `cargo run` unless absolutely necessary, and ask before starting one.

- Prefer `cargo check` to verify code compiles -- it skips codegen and reuses the incremental cache.
- Run targeted tests (`cargo test -p fold-core --lib <test_name>`) rather than the full suite.
- Verify behaviour with lighter methods first: read the code path, query `data/fold.db` directly with sqlite3, or exercise a server that is already running.
- Do not rebuild and start a server just to exercise an endpoint. Note the manual verification step for the user instead.

## Releases

Release the backend from this repository only. Bump the version in `Cargo.toml`, commit the change, then create and push the matching `vX.Y.Z` tag. The tag push builds and publishes `ghcr.io/1p-dev/fold-community` through CI.

Do not build locally before publishing unless the user asks. Check recent tags before creating a new one, and ensure the tag points at the version-bump commit.

---

## Before You Start

Decide (or ask your human) the following. When in doubt, go with the recommended defaults.

1. **Where will this run?** Local machine, VPS, or cloud. Any Linux/macOS/Windows host works.
2. **Docker or bare metal?** Docker compose is recommended. Bare metal works but you manage Qdrant yourself.
3. **Embedding provider?** Gemini is recommended (free tier, good quality). See [Embedding Providers](#embedding-providers).
4. **LLM provider for indexing?** CLIProxyAPI is recommended (routes through a Claude subscription, near-free). See [LLM Provider](#llm-provider-for-indexing).
5. **Do you want the UI?** Optional. See the [fold-ui repo](https://github.com/1p-dev/fold-ui).
6. **Local only or web-exposed?** Fold and the UI can run locally (localhost) or be exposed on the internet. If web-exposed, use a reverse proxy (Traefik recommended). The API and UI can share a single domain -- Traefik routes static assets to the UI and API calls to Fold. Everything is secured by API token, so public exposure is safe. See [Deployment skill](./skills/deploying-fold/SKILL.md) for Traefik config.

---

## Infrastructure

### Qdrant (Required)

Qdrant is the vector database that powers semantic search. It must be running before Fold starts.

```bash
# Standalone
docker run -d --name qdrant --restart unless-stopped \
  -p 6333:6333 -p 6334:6334 \
  -v qdrant-data:/qdrant/storage \
  qdrant/qdrant:latest
```

Fold connects via gRPC on port 6334. The REST API on 6333 is useful for health checks and debugging.

### Ports

| Service | Default Port | Protocol | Notes |
|---------|-------------|----------|-------|
| Fold API | 8765 | HTTP | Main server |
| Qdrant REST | 6333 | HTTP | Health checks, dashboard |
| Qdrant gRPC | 6334 | gRPC | Fold connects here |
| Fold UI | 80 (Docker) / 5173 (dev) | HTTP | Optional web interface |

### Docker (Recommended)

Pre-built images are available from GitHub Container Registry:

```bash
docker pull ghcr.io/1p-dev/fold-community:latest
docker pull ghcr.io/1p-dev/fold-community-ui:latest  # optional
```

You are free to choose your own proxy setup (Traefik, nginx, Caddy) or none at all. Docker compose handles internal networking between Fold and Qdrant automatically.

---

## Embedding Providers

**All vectors must be 768 dimensions. This is non-negotiable -- mixing dimensions breaks search entirely.**

| Provider | Model | Env Var | Cost | Recommended |
|----------|-------|---------|------|-------------|
| **Gemini** | `gemini-embedding-001` | `GOOGLE_API_KEY` | Free tier (60 req/min) | Yes |
| Ollama | `nomic-embed-text` | `OLLAMA_URL` | Free (local) | Budget/offline option |
| OpenAI | `text-embedding-3-small` | `OPENAI_API_KEY` | Paid (minor) | Works well |

- Gemini produces native 768-dimension vectors and has a generous free tier. Get a key at https://aistudio.google.com/apikey
- Ollama runs locally with zero cost but needs a GPU for reasonable speed and is less accurate than Gemini.
- OpenAI models are standardised to 768 dimensions via the API `dimensions` parameter.
- Fold handles provider fallback automatically: Gemini > OpenAI > Ollama (by default priority).

**If you change embedding provider after indexing, you must re-index everything.** Different providers produce incompatible vector spaces even at the same dimension count.

---

## LLM Provider (for Indexing)

Fold uses LLM calls to generate summaries during indexing. The first index of a project is **extremely LLM-heavy** -- hundreds to thousands of calls depending on codebase size. After the initial index, incremental updates are much lighter.

> **WARNING: Indexing via direct API pricing can cost tens of dollars per project.**
>
> We **strongly recommend** routing LLM calls through an existing subscription (Claude Code, ChatGPT Plus, etc.) using a proxy like CLIProxyAPI. This turns what would be $10--50+ in API charges into effectively zero additional cost. Do not use direct API keys for indexing unless you have budget for it and understand the volume involved.

| Provider | Env Vars | Cost | Recommended |
|----------|----------|------|-------------|
| **CLIProxyAPI** | `OPENAI_COMPAT_BASE_URL`, `OPENAI_COMPAT_API_KEY`, `OPENAI_COMPAT_MODEL` | Near-free (uses existing subscription) | **Strongly recommended** |
| OpenRouter | `OPENROUTER_API_KEY`, `OPENROUTER_MODEL` | Varies (cheap models available) | Good alternative |
| Ollama | Via dynamic provider config | Free (local) | Slower, less accurate |
| Anthropic | `ANTHROPIC_API_KEY` | **Expensive at indexing volume** | Use only if budgeted |
| OpenAI | `OPENAI_API_KEY` | **Expensive at indexing volume** | Use only if budgeted |

**[CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI)** wraps Claude Code, Gemini CLI, ChatGPT Codex, and other AI subscriptions as an OpenAI-compatible API. It exposes a local endpoint that Fold connects to via `OPENAI_COMPAT_BASE_URL`. If you already pay for Claude Code, Gemini, or ChatGPT -- you already have what you need. This is by far the cheapest way to run Fold.

Multiple providers can coexist. Fold tries them in priority order (lower number = tried first) and falls back on failure.

### Dynamic provider config

For advanced setups, configure multiple named providers:

```bash
LLM_PROVIDER_PRIMARY_TYPE=openai_compat
LLM_PROVIDER_PRIMARY_BASE_URL=http://localhost:8080
LLM_PROVIDER_PRIMARY_API_KEY=anything
LLM_PROVIDER_PRIMARY_MODEL=claude-sonnet-4-20250514
LLM_PROVIDER_PRIMARY_PRIORITY=1

LLM_PROVIDER_FALLBACK_TYPE=openrouter
LLM_PROVIDER_FALLBACK_API_KEY=sk-or-...
LLM_PROVIDER_FALLBACK_MODEL=anthropic/claude-haiku-4.5
LLM_PROVIDER_FALLBACK_PRIORITY=5
```

---

## Quick Start

### docker-compose.yml

```yaml
services:
  fold:
    image: ghcr.io/1p-dev/fold-community:latest
    ports:
      - "8765:8765"
    environment:
      - HOST=0.0.0.0
      - PORT=8765
      - DATABASE_PATH=/data/fold.db
      - QDRANT_URL=http://qdrant:6334
      - GOOGLE_API_KEY=${GOOGLE_API_KEY}
      - OPENAI_COMPAT_BASE_URL=${OPENAI_COMPAT_BASE_URL}
      - OPENAI_COMPAT_API_KEY=${OPENAI_COMPAT_API_KEY}
      - OPENAI_COMPAT_MODEL=${OPENAI_COMPAT_MODEL}
      - ADMIN_BOOTSTRAP_TOKEN=${ADMIN_BOOTSTRAP_TOKEN}
    volumes:
      - fold-data:/data
    depends_on:
      qdrant:
        condition: service_healthy
    healthcheck:
      test: ["CMD", "curl", "-f", "http://localhost:8765/health"]
      interval: 10s
      timeout: 5s
      retries: 3
      start_period: 30s
    restart: unless-stopped

  qdrant:
    image: qdrant/qdrant:latest
    ports:
      - "6333:6333"
      - "6334:6334"
    volumes:
      - qdrant-data:/qdrant/storage
    healthcheck:
      test: ["CMD-SHELL", "timeout 2 bash -c '</dev/tcp/localhost/6333' || exit 1"]
      interval: 10s
      timeout: 5s
      retries: 5
      start_period: 15s
    restart: unless-stopped

volumes:
  fold-data:
  qdrant-data:
```

### Recommended .env

```bash
# Embeddings (Gemini -- free tier)
GOOGLE_API_KEY=<your-gemini-api-key>

# LLM (CLIProxyAPI -- routes through your subscription)
OPENAI_COMPAT_BASE_URL=http://host.docker.internal:<cliproxy-port>
OPENAI_COMPAT_API_KEY=anything
OPENAI_COMPAT_MODEL=claude-sonnet-4-20250514

# Admin bootstrap token (generate something random)
ADMIN_BOOTSTRAP_TOKEN=fold-<random-string>

# Optional: folders non-admin users may root local projects in, split like
# PATH. Unset means only admins can create or relocate local projects.
# FOLD_LOCAL_ROOTS=/data/projects
```

If not using CLIProxyAPI, replace the `OPENAI_COMPAT_*` variables with your preferred provider:

```bash
# OpenRouter alternative
OPENROUTER_API_KEY=sk-or-...
OPENROUTER_MODEL=anthropic/claude-haiku-4.5
```

### First Run

```bash
docker compose up -d
# Wait for healthy
curl http://localhost:8765/health

# Bootstrap admin user
curl -X POST http://localhost:8765/auth/bootstrap \
  -H "Content-Type: application/json" \
  -d '{"bootstrap_token":"fold-<your-token>","email":"admin@example.com"}'
```

The bootstrap response returns an API token. **Save it** -- you need it for everything below.

---

## Deployment Checklist

Run through this in order. Do not add projects or start indexing until every check passes.

### Install checklist

- [ ] Docker and Docker Compose installed
- [ ] Qdrant container running and healthy
- [ ] Fold container running and healthy
- [ ] `.env` configured with embedding provider key
- [ ] `.env` configured with LLM provider
- [ ] Admin bootstrapped, API token saved

### Verification checklist

After Fold is running, verify each component before adding projects:

**1. Qdrant is reachable**

```bash
curl http://localhost:6333/healthz
# Expected: {"title":"qdrant - vectorass engine","version":"..."}
```

**2. Fold health check passes**

```bash
curl http://localhost:8765/health
# Expected: {"status":"healthy","version":"..."}
```

**3. Embedding providers are configured**

```bash
curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/embedding
```

You should see at least one provider listed with `status: "available"`. If the list is empty or all providers show errors, your embedding API key is wrong or missing.

**Test the embedding provider:**

```bash
curl -X POST -H "Authorization: Bearer <TOKEN>" \
  http://localhost:8765/providers/embedding/<PROVIDER_ID>/test
```

This sends a test embedding request. It should return successfully. If it fails, fix the API key before proceeding.

**4. LLM providers are configured**

```bash
curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/llm
```

At least one provider should be listed. Test it:

```bash
curl -X POST -H "Authorization: Bearer <TOKEN>" \
  http://localhost:8765/providers/llm/<PROVIDER_ID>/test
```

**5. System status**

```bash
curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/status
```

This returns detailed system information including database status, Qdrant connectivity, provider health, and background job state.

**Do not add projects until all five checks pass.** Indexing with broken providers wastes time and produces incomplete results.

---

## Platform-Specific Guides

Read the guide for your agent platform:

| Platform | Guide |
|----------|-------|
| **Claude Code** | [agents/CLAUDECODE.md](./agents/CLAUDECODE.md) |
| **OpenClaw** | [agents/OPENCLAW.md](./agents/OPENCLAW.md) |

If your platform is not listed, follow the generic instructions above and adapt. The core requirements are the same: Qdrant running, embedding key configured, LLM provider set, Fold started.

---

## Reporting Issues

If you encounter bugs, unclear documentation, or deployment problems, file an issue on the correct repository:

- **Backend issues** (server, API, providers, indexing): https://github.com/1p-dev/fold/issues
- **Frontend issues** (UI, display, browser): https://github.com/1p-dev/fold-ui/issues

Include: what you tried, what happened, relevant logs, and your environment (OS, Docker version, provider config). PRs with fixes are welcome.

---

## Memory

<!-- engram_installed_from: aabd709 -->

This repo uses Engram with **project memory**.

### Session start
1. Load `internal-notes` -- scan Protocol and Conscious tier
2. Search Fold for current task context (project slugs are in memory.md)

### On every response
Follow the "Before every response" checklist in `internal-notes`. Always search Fold before grepping source files.

### After context compaction
Re-read this file and `internal-notes` immediately before continuing work.

### User triggers

When the user says any of the following, act immediately:

- **"remember this"** or **"remember everything"**: write a compressed summary of the conversation so far to `internal-notes/session-YYYY-MM-DD.md`, then spawn Engram with "Process internal-notes/session-YYYY-MM-DD.md". Include the key exchanges, decisions, and context.
- **"remember [specific fact]"**: spawn Engram directly with "Remember: [the fact]". No file needed.
- **"remember what just happened"**: write a summary of the most recent topic to `internal-notes/recent-YYYY-MM-DD.md`, then spawn Engram with "Process internal-notes/recent-YYYY-MM-DD.md".

These are not suggestions. When the user says "remember", you act.

### Remembering (automatic)

You can also spawn Engram on your own when you learn something worth keeping:

- Quick fact: Spawn Engram with "Remember: [what you learned]"
- Large content: write to `internal-notes/`, then spawn Engram with "Process internal-notes/filename.md"
- With context: Spawn Engram with "User said to remember this. Process internal-notes/file.md"

### Before committing

Before any significant or final commit-and-push, run a "remember" pass first. Write a session summary to `internal-notes/`, spawn Engram, and **wait for Engram to report back** before committing. This ensures decisions, context, and rationale from the session are captured in memory before the code ships. Do not skip this for large changes.

### Prompting the user

Occasionally remind the user to remember things, especially:

- After a long stretch of work with many decisions or findings
- When the conversation has covered important context that is not yet in memory
- When the user shares transcripts, meeting notes, or planning documents
- Before the session ends naturally

A gentle prompt is enough: "There is a fair amount of context from this session -- want me to remember it?" Do not nag, but do not let significant work go unrecorded either.

### Hit tracking

When you reference a memory (read the linked file or use it in conversation), tell Engram: "Bump srv/engram/path/to/file.md"

### Spawning

To spawn Engram: read `.claude/agents/engram.md`, then use the Task tool with `subagent_type: "general-purpose"`. The prompt must start with the full contents of the agent file, followed by `---`, followed by your command. This ensures Engram runs with its own instructions, not as a generic agent.

### Running Engram

When the user asks to ‘run Engram’ without naming a specific command, first inspect `internal-notes/` and process every pending inbox file. Do not run `Sleep` alone while inbox material is pending. Preserve important platform facts, chronology, rationale, resolutions, and operational context so future agents can understand what happened. Remove an inbox file only after Engram has captured its useful event and concept knowledge.

### Updating

When the user asks to update Engram, read [UPDATE.md](https://github.com/1p-dev/fold-community/blob/main/UPDATE.md) for recent changes, then read `.claude/agents/engram.md` and follow its Updating section.

### Sleep

Run periodically (nightly or on session end): Spawn Engram with "Sleep"

---

## Further Reading

- [Deployment skill](./skills/deploying-fold/SKILL.md) -- detailed deployment with Traefik, TLS, and production hardening
- [Wiki](https://github.com/1p-dev/fold/wiki) -- full documentation
- [UI repo](https://github.com/1p-dev/fold-ui) -- React web interface
- [Configuration reference](https://github.com/1p-dev/fold/wiki/Configuration) -- all environment variables
