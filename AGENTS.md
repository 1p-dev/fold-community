# Fold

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

## Skills

- [deploying-fold](skills/deploying-fold/SKILL.md): read it to deploy, configure or verify a Fold server. It holds what this file held from "Before You Start" to "Platform-Specific Guides".
- [skill-first-principles](dev-skills/skill-first-principles/SKILL.md): applies to all work in this repo, as a general rule. A copy, word for word; the original is `runtime/assets/skill-data/skill-first-principles/SKILL.md` in `1p-dev/arc`.

## Deployment safeguards

6. **Local only or web-exposed?** Fold and the UI can run locally (localhost) or be exposed on the internet. If web-exposed, use a reverse proxy (Traefik recommended). The API and UI can share a single domain -- Traefik routes static assets to the UI and API calls to Fold. Everything is secured by API token, so public exposure is safe. See [Deployment skill](./skills/deploying-fold/SKILL.md) for Traefik config.

**All vectors must be 768 dimensions. This is non-negotiable -- mixing dimensions breaks search entirely.**

**If you change embedding provider after indexing, you must re-index everything.** Different providers produce incompatible vector spaces even at the same dimension count.

> **WARNING: Indexing via direct API pricing can cost tens of dollars per project.**
>
> We **strongly recommend** routing LLM calls through an existing subscription (Claude Code, ChatGPT Plus, etc.) using a proxy like CLIProxyAPI. This turns what would be $10--50+ in API charges into effectively zero additional cost. Do not use direct API keys for indexing unless you have budget for it and understand the volume involved.

```bash
# Admin bootstrap token (generate something random)
ADMIN_BOOTSTRAP_TOKEN=fold-<random-string>

# Optional: folders non-admin users may root local projects in, split like
# PATH. Unset means only admins can create or relocate local projects.
# FOLD_LOCAL_ROOTS=/data/projects
```

The bootstrap response returns an API token. **Save it** -- you need it for everything below.

Run through this in order. Do not add projects or start indexing until every check passes.

**Do not add projects until all five checks pass.** Indexing with broken providers wastes time and produces incomplete results.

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
