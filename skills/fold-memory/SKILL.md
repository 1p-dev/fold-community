---
name: fold-memory
description: Semantic search and session transcript conversion for AI agent memory using Fold. Use when recalling past conversations, searching memories, converting session transcripts, or setting up agent memory workflows. Triggers on keywords like recall, memory, search memories, what did we discuss, past conversations, session history, context.
---

# Agent Memory with Fold

Semantic search over agent memory using [Fold](https://fold.dev). Fold indexes markdown files automatically via its filesystem watcher -- write files to a watched directory, and they become searchable. This skill provides recall (search) and session transcript conversion scripts.

## Requirements

- **Fold** instance with a project (local filesystem provider or GitHub-connected)
- `curl` and `jq` available
- Fold config at `~/.config/fold/env`:
  ```bash
  FOLD_URL="https://fold.example.com"
  FOLD_TOKEN="fold_yourtoken"
  FOLD_PROJECT_ID="your-project-uuid"
  ```

## Quick Reference

```bash
# Search all memories
scripts/recall.sh "what did we discuss about authentication" 5

# Convert session transcripts to markdown
scripts/convert-sessions.sh --recent 50
scripts/convert-sessions.sh --all
```

## How It Works

Fold watches a directory of markdown files and indexes them for semantic search. The agent writes markdown files (session summaries, decisions, notes) into the watched directory. Fold indexes them automatically -- no manual reindex needed.

The `recall.sh` script queries Fold's search API and returns semantically relevant results with titles, scores, sources, and content.

## Scripts

### recall.sh -- Search memories

```bash
scripts/recall.sh "search query" [limit]
```

Searches Fold for semantically relevant memories. Returns titles, similarity scores, source types, file paths, and content. Use before answering questions about past work, decisions, or preferences.

The search endpoint supports semantic similarity with a decay-based strength model. Results include:
- **score** -- semantic similarity (0.0--1.0)
- **source** -- where the memory came from (file, agent, git)
- **file_path** -- original file path if applicable

### convert-sessions.sh -- Batch convert transcripts

```bash
scripts/convert-sessions.sh --all                # All sessions
scripts/convert-sessions.sh --recent 50          # Latest 50
scripts/convert-sessions.sh --all 0 /path/to/sessions /path/to/output
```

Converts JSONL session transcripts to clean markdown for Fold indexing. Filters out noise: exec notifications, heartbeats, empty tool calls, short acks (<30 chars), and sessions with fewer than 3 meaningful messages.

Designed for [OpenClaw](https://openclaw.ai) transcripts but adaptable to any JSONL format.

### convert-session-single.sh -- Convert one transcript

```bash
scripts/convert-session-single.sh /path/to/session.jsonl [output_dir]
```

Converts a single JSONL file. Used internally by `convert-sessions.sh` and `session-watcher.sh`.

### session-watcher.sh -- Auto-convert daemon

Watches a sessions directory via `inotifywait` and converts new JSONL files automatically. Run as a systemd user service:

```bash
scripts/session-watcher.sh [sessions_dir]
```

Requires `inotify-tools`.

## Fold Setup

Create a local provider project pointing at your memory directory:

```bash
source ~/.config/fold/env

curl -X POST "$FOLD_URL/projects" \
  -H "Authorization: Bearer $FOLD_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "slug": "my-agent",
    "name": "My Agent",
    "provider": "local",
    "root_path": "/path/to/memory"
  }'
```

If running Fold in Docker, mount the memory directory (read-only is fine):
```yaml
volumes:
  - /path/to/memory:/path/to/memory:ro
```

## Search API Reference

The recall script calls `POST /projects/{project_id}/search` with:

```json
{
  "query": "natural language search query",
  "limit": 5
}
```

Additional optional filters: `source` (agent/file/git), `tags`, `author`, `file_pattern`, `after`/`before` (ISO 8601), `min_score` (default 0.4).

Response includes `results[]` with `title`, `content`, `score`, `strength`, `combined_score`, and `metadata` (source, file_path, author, tags).
