# Fold

## Read this first

- This file is for everyone who works on this repo: any agent, any tool, any developer. Keep it true for all of them.
- Keep local information out of it: nothing about one person's machine, paths, accounts or team setup. That belongs in your own tool's settings or memory.
- Do not assume a tool. Some agents reading this will not have the tools others have.
- This repo is large enough that you must work with a memory and code search system, such as Fold, and not from reading files alone. If you have none, stop and tell your developer: it needs setting up before you work here.

This repo is medium or larger (more than 100 code files). Decided 19 November 2026; look again only if that clearly changes.

Fold is a semantic memory system for development teams and AI agents. It indexes codebases, stores decisions, and retrieves full context via natural language search. Built with Rust/Axum, Qdrant vectors, and SQLite metadata, as a Rust workspace in `crates/`. The web UI is a separate repository, [fold-ui](https://github.com/1p-dev/fold-ui).

## Rules for every change

- **Search before you read.** Ask Fold's semantic search (`memory_search`) a descriptive question ("how the indexer persists progress per file") to find code, session memories and commit history; grep only for an exact string in a file you already found. If you have no index of this repo yet, make one: run a Fold ([skills/deploying-fold](skills/deploying-fold/SKILL.md)), add this folder as a local project ([skills/fold-projects](skills/fold-projects/SKILL.md)) and connect your agent to its `/mcp` endpoint (README, "Connect Claude Code"). A first index makes hundreds to thousands of LLM calls: route it through a subscription proxy or a cheap model, never through direct API keys without a budget.
- **Builds are heavy.** Do not run `cargo build` or `cargo run` unless you must, and ask before starting one. Prefer `cargo check` and targeted tests. [building-and-testing](dev-skills/building-and-testing/SKILL.md) has the details.
- **Never put a secret value** (an API key, the bootstrap token) in memory, an issue or source control.
- **Reporting.** Backend bugs go to [1p-dev/fold](https://github.com/1p-dev/fold/issues), UI bugs to [1p-dev/fold-ui](https://github.com/1p-dev/fold-ui/issues), with what you tried, what happened, the relevant logs and your environment. Open work is tracked outside this repo; an issue is the way in.

## For maintainers

- Release the backend from this repository only: bump the version in `Cargo.toml`, commit it, then tag that commit `vX.Y.Z` (check recent tags first). The tag push builds and publishes the public image `ghcr.io/1p-dev/fold-community` through CI and cannot be taken back: push a tag only with the owner's go, and never move or delete a pushed tag. Do not build locally before publishing unless asked. See [releasing](dev-skills/releasing/SKILL.md).

## Two folders of skills

- `dev-skills/` is for people who change this repo. Read the one that fits:
  - [building-and-testing](dev-skills/building-and-testing/SKILL.md): before you compile, run a local server or add a test.
  - [releasing](dev-skills/releasing/SKILL.md): before you bump a version, tag or write release notes. Maintainers only.
  - skill-first-principles (coming in a follow-up PR, then linked here): before you add or change a skill or this file. It will be a copy, word for word; the original is in the `1p-dev/arc` repository, and a copy is never edited here.
- `skills/` is the product: it teaches a user's agent to run a Fold server. Start at [using-fold](skills/using-fold/SKILL.md). To install Fold, read [deploying-fold](skills/deploying-fold/SKILL.md); `docs/deployment.md` covers Traefik and TLS, and `docker-compose.example.yml` and `.env.example` are the templates.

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
