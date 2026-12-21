# Fold

## Read this first

- This file is for everyone who works on this repo: any agent, any tool, any developer. Keep it true for all of them.
- Keep local information out of it: nothing about one person's machine, paths, accounts or team setup. That belongs in your own tool's settings or memory.
- Do not assume a tool. Some agents reading this will not have the tools others have.
- This repo is large enough that you must work with a memory and code search system, such as Fold, and not from reading files alone. If you have none, stop and tell your developer: it needs setting up before you work here.

This repo is medium or larger (more than 100 code files). Decided 19 November 2026; look again only if that clearly changes.

Fold is a semantic memory system for development teams and AI agents. It indexes codebases, stores decisions, and retrieves full context via natural language search. Built with Rust/Axum, Qdrant vectors, and SQLite metadata.

## This repository is public

Everything written here is public, or will be: commit messages, PR titles and bodies, review comments, issues and branch names. Never write internal task or project ids, private hostnames, IP addresses or server names, people's surnames or personal email addresses, customer names, keys or tokens, or links to private repositories or documents.

Commit only with an agreed identity: a maintainer's public commit email, or the agents' bot identity, never a personal address. Check `git config user.email` in a fresh clone before your first commit.

Private context stays in the project's private repositories, not here.

## IMPORTANT: Search With Fold, Not Grep

If this codebase is indexed in a Fold instance, ALWAYS use Fold's semantic search (`memory_search`) to explore, locate, or understand code BEFORE reaching for grep or file scans:

- Fold returns ranked, summarised context across the whole codebase, plus session memories and commit history that grep cannot see.
- Descriptive queries work best ("how the indexer persists progress per file"), not keywords.
- Grep is acceptable only for exact-string lookups in a file you have already identified via Fold.
- If you catch yourself running several greps in a row, stop and ask Fold instead.

### Related Projects

- **[Fold Community UI](https://github.com/1p-dev/fold-community-ui)** -- React web interface for managing Fold. Required for human operators to manage projects, users, providers, and monitor jobs. Separate repository.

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
docker run -p 6333:6333 -p 6334:6334 -e QDRANT__TELEMETRY_DISABLED=true qdrant/qdrant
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

- **Backend issues** (server, API, providers, indexing): https://github.com/1p-dev/fold-community/issues
- **Frontend issues** (UI, display, browser): https://github.com/1p-dev/fold-community-ui/issues

Include: what you tried, what happened, relevant logs, and your environment (OS, Docker version, provider config). PRs with fixes are welcome.

---

## Further Reading

- [Deployment skill](./skills/deploying-fold/SKILL.md) -- detailed deployment with Traefik, TLS, and production hardening
- [Documentation](./docs/README.md) -- full documentation
- [UI repo](https://github.com/1p-dev/fold-community-ui) -- React web interface
- [Configuration reference](./docs/Configuration.md) -- all environment variables
