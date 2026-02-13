---
name: fold-memory
description: Persistent memory system for AI agents using Fold semantic search and file-based storage. Designed for OpenClaw agents but works with any agent that has filesystem access. Use when remembering things, recalling past conversations, managing agent memory, writing memories, searching memories, or designing memory workflows. Triggers on keywords like remember, recall, memory, forget, what did we discuss, short-term, long-term, context, knowledge.
---

# Agent Memory with Fold

Persistent memory for AI agents with filesystem access. Designed primarily for [OpenClaw](https://openclaw.org) agents, but works with any agent that can read and write files. Fold provides semantic search over markdown files -- write files, Fold indexes them automatically.

## Requirements

- **Fold** instance with a local filesystem provider project
- Agent with filesystem read/write access to a workspace directory
- `curl` and `jq` available
- Fold config at `~/.config/fold/env`:
  ```bash
  FOLD_URL="https://fold.example.com"
  FOLD_TOKEN="fold_yourtoken"
  FOLD_PROJECT_ID="your-project-uuid"
  ```

## Quick Reference

```bash
# Recall — search all memories
scripts/recall.sh "what did we discuss about authentication" 5

# Remember — write a file, then register it
echo "# Decision\nWe chose PostgreSQL for..." > memory/conversations/2026-02-12-database-choice.md
scripts/remember.sh "Chose PostgreSQL for the main DB" "memory/conversations/2026-02-12-database-choice.md"
```

## Memory Architecture

Three layers: hot (loaded every session), warm (Fold search), cold (raw transcripts).

```
HOT    MEMORY.md + short-term.md     ← Loaded every session
       │
WARM   memory/**/*.md                ← Searchable via Fold
       │
COLD   ~/.openclaw/agents/*/sessions/*.jsonl  ← Raw transcripts, never lost
```

### Hot Layer — Bootstrap Files

Loaded into context every session:

**MEMORY.md** — Slim index (~100 lines max). Short blurbs linking to detail files:
```markdown
## People
- **Alice** — Lead engineer → [details](memory/concepts/people/alice.md)

## Projects
- **Fold** — Semantic memory system → [details](memory/concepts/projects/fold.md)
```

**memory/short-term.md** — Rolling FIFO of 30 most recent items:
```markdown
# Short-Term Memory
1. [2026-02-12 19:11] Redesigned memory system → [memory/conversations/2026-02-12-memory-redesign.md]
2. [2026-02-12 16:37] Updated Fold containers → [memory/conversations/2026-02-12-fold-update.md]
```

### Warm Layer — Fold Semantic Search

All files in `memory/` are indexed by Fold's filesystem watcher. Write a markdown file → Fold detects and indexes it automatically. No manual reindex needed.

### Cold Layer — Session Transcripts

OpenClaw stores full conversation transcripts as JSONL at `~/.openclaw/agents/{id}/sessions/`. Context compression only affects the active window -- the JSONL is never deleted. Convert to markdown for Fold indexing using the included scripts.

> **Other agents**: If your agent stores session transcripts in a different format or location, adapt the conversion scripts accordingly. The key principle is the same -- convert raw transcripts to markdown files in `memory/sessions/` so Fold can index them.

## Workspace Layout

```
workspace/
├── MEMORY.md                        ← Slim index (loaded every session)
├── memory/
│   ├── short-term.md                ← FIFO 30 recent items (loaded every session)
│   ├── concepts/                    ← Permanent knowledge
│   │   ├── people/                  ← People profiles
│   │   ├── projects/                ← Project overviews
│   │   └── infrastructure/          ← Systems, services, config
│   ├── conversations/               ← Decisions & session summaries
│   │   └── YYYY-MM-DD-{slug}.md
│   ├── sessions/                    ← Auto-converted transcripts
│   │   └── {session-id}.md
│   ├── dictations/                  ← Voice transcriptions
│   │   └── YYYY-MM-DD-HH-MM.md
│   └── temporal/                    ← Periodic snapshots
│       └── YYYY/MM/DD/HH-MM.md
```

### What Goes Where

| Type | Location | Example |
|------|----------|---------|
| People | `memory/concepts/people/` | Team profiles, family |
| Projects | `memory/concepts/projects/` | Project overviews |
| Infrastructure | `memory/concepts/infrastructure/` | Services, config |
| Decisions/events | `memory/conversations/YYYY-MM-DD-slug.md` | Architecture decisions |
| Periodic snapshots | `memory/temporal/YYYY/MM/DD/HH-MM.md` | Cron context saves |
| Voice dictations | `memory/dictations/YYYY-MM-DD-HH-MM.md` | Verbatim transcriptions |
| Session transcripts | `memory/sessions/` | Auto-converted from JSONL |

## Scripts

### recall.sh — Search memories

```bash
scripts/recall.sh "search query" [limit]
```

Searches Fold for semantically relevant memories. Returns titles, scores, and content. **Primary recall tool** — use before answering any question about past work, decisions, or preferences.

### remember.sh — Store a memory

```bash
# 1. Write the file
# 2. Register it
scripts/remember.sh "Short description" "memory/path/to/file.md"
```

Updates `short-term.md` (FIFO, pushes to position 1, drops item 31+). Fold picks up the new file automatically via filesystem watcher.

### convert-sessions.sh — Batch convert transcripts

```bash
scripts/convert-sessions.sh --all       # All sessions
scripts/convert-sessions.sh --recent 50 # Latest 50
```

Converts OpenClaw JSONL session transcripts to clean markdown. Filters out:
- Exec completion notifications
- Heartbeat polls and acks
- Empty tool-call-only messages
- Short assistant acks (<30 chars)
- Sessions with <3 meaningful messages

### session-watcher.sh — Auto-convert daemon

Watches the sessions directory via `inotifywait`. Converts new JSONL files to markdown automatically. Run as a systemd service:

```ini
# ~/.config/systemd/user/session-watcher.service
[Unit]
Description=Session Watcher — converts JSONL transcripts to markdown for Fold

[Service]
Type=simple
ExecStart=/path/to/skills/agent-fold/scripts/session-watcher.sh
Restart=on-failure
RestartSec=10

[Install]
WantedBy=default.target
```

```bash
systemctl --user enable --now session-watcher
```

Requires `inotify-tools` (`apt install inotify-tools`).

## Fold Setup

Create a local provider project pointing at `memory/`:

```bash
source ~/.config/fold/env

curl -X POST "$FOLD_URL/projects" \
  -H "Authorization: Bearer $FOLD_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "slug": "my-agent",
    "name": "My Agent",
    "provider": "local",
    "root_path": "/path/to/workspace/memory"
  }'
```

Mount in Docker (read-only is fine — agent writes to the host filesystem):
```yaml
volumes:
  - /path/to/workspace/memory:/path/to/workspace/memory:ro
```

Fold's filesystem watcher detects changes and indexes automatically.

## MEMORY.md Guidelines

- Maximum ~100 lines
- Each entry: 1-2 lines — blurb + link to detail file
- No full content — just enough to know it exists
- Update only for major new categories, people, projects
- Links use relative paths: `→ [details](memory/concepts/people/name.md)`

## Agent Bootstrap Integration

Add to the agent's session startup (e.g. `AGENTS.md`):

```markdown
## Every Session
1. Read `memory/short-term.md` — recent context
2. Read `MEMORY.md` — index of important things
3. For recall, use: `scripts/recall.sh "query"`
4. For remembering, write file then: `scripts/remember.sh "desc" "path"`
```

## Design Decisions

- **Fold replaces local search** — semantic search across all memory files, sessions, and conversations
- **Filesystem is the source of truth** — write markdown files, Fold watches and indexes them
- **JSONL transcripts are never lost** — context compression only affects the active window
- **Session conversion filters aggressively** — only meaningful exchanges become searchable
- **short-term.md bridges hot and warm** — tells the agent what happened recently without a Fold query
- **No manual reindex** — Fold's filesystem watcher handles indexing automatically
