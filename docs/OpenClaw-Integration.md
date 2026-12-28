# OpenClaw Integration

Set up Fold as persistent semantic memory for your [OpenClaw](https://openclaw.ai) agent. This guide walks through creating a memory project, connecting your agent, and choosing between two integration modes.

> **For the agent reading this:** follow these instructions step by step. At each decision point, ask the human operator before proceeding.

---

## What Fold provides

Fold indexes markdown files and makes them searchable with natural language queries. Your agent writes memories as files; Fold watches the filesystem and indexes them automatically. When you need to recall something, you search Fold instead of scanning files yourself.

This gives your agent:

- **Semantic recall**: search past decisions, conversations, and knowledge by meaning, not keywords
- **Persistent context**: survive context compression and session boundaries
- **Structured knowledge**: organise memories into categories (concepts, decisions, sessions, temporal snapshots)

---

## Prerequisites

Before starting, you need:

- **A running Fold instance** (see [Getting Started](./Getting-Started.md) for setup)
- **An API token** (see [Users and API Keys](./Users-and-API-Keys.md) for how to create one)
- **curl and jq** available on the agent's system
- **Filesystem access** to a workspace directory where the agent can read and write files

---

## Step 1: Create a Fold config file

Store your Fold connection details where the agent's scripts can find them:

```bash
mkdir -p ~/.config/fold
cat > ~/.config/fold/env << 'EOF'
FOLD_URL="https://fold.example.com"
FOLD_TOKEN="fold_xxxxxxxxxxxxxxxxxxxxxxxxxxxx"
EOF
```

Replace the URL with your Fold instance address and the token with your API token.

### Getting an API token

If you do not yet have a token:

1. Log in to the Fold web UI (or use an unrestricted admin API token such as the bootstrap admin token)
2. Create a token via the UI or, as an admin, via the API:

```bash
curl -X POST https://fold.example.com/auth/tokens \
  -H "Authorization: Bearer <admin_token>" \
  -H "Content-Type: application/json" \
  -d '{"name": "openclaw-agent"}'
```

Non-admin users create tokens from a signed-in browser session cookie (`-b "fold_session=<session_id>"` with a same-origin `Origin` header) rather than an API token.

The response contains a `token` field (format: `fold_xxxx...`). Copy it to your config file. The token is only shown once.

For full details, see [Users and API Keys](./Users-and-API-Keys.md#api-keys-and-tokens).

---

## Step 2: Create a memory project

Create a local filesystem project in Fold that points to your agent's memory directory:

```bash
source ~/.config/fold/env

curl -X POST "$FOLD_URL/projects" \
  -H "Authorization: Bearer $FOLD_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "slug": "my-agent",
    "name": "My Agent Memory",
    "provider": "local",
    "root_path": "/path/to/workspace/memory"
  }'
```

Replace `/path/to/workspace/memory` with the absolute path to the directory where you want the agent to store its memory files. If Fold runs in Docker, this path must be mounted into the container:

```yaml
# In your docker-compose.yml, under the fold service:
volumes:
  - /path/to/workspace/memory:/path/to/workspace/memory:ro
```

Read-only mounting is fine. The agent writes files on the host filesystem; Fold only needs to read them for indexing.

Save the project ID from the response. Add it to your config:

```bash
echo 'FOLD_PROJECT_ID="<project-id-from-response>"' >> ~/.config/fold/env
```

---

## Step 3: Choose your integration mode

There are two ways to use Fold with OpenClaw. **Ask the human operator which they prefer before proceeding.**

### Option A: Use Fold tools directly

Use Fold's REST API as a supplementary search and memory layer alongside whatever memory system you already have. This is the simplest setup.

You search and store memories via API calls:

```bash
source ~/.config/fold/env

# Search memories
curl -X POST "$FOLD_URL/projects/$FOLD_PROJECT_ID/memories/search" \
  -H "Authorization: Bearer $FOLD_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"query": "what we decided about authentication", "limit": 10}'

# Get AI-ready context for a task
curl -X POST "$FOLD_URL/projects/$FOLD_PROJECT_ID/context" \
  -H "Authorization: Bearer $FOLD_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"task": "how does the payment service work", "max_tokens": 4000}'
```

To store new memories, write a markdown file to the memory directory. Fold's filesystem watcher picks it up and indexes it automatically:

```bash
cat > /path/to/workspace/memory/decisions/2026-02-13-database-choice.md << 'EOF'
# Database Choice

We chose PostgreSQL for the main database because of its JSON support
and mature ecosystem. SQLite was considered but ruled out for the
multi-tenant use case.
EOF
```

With Option A, you keep your existing memory workflow and add Fold as a search layer on top.

### Option B: Replace your memory system with fold-memory

The `fold-memory` skill provides a complete three-layer memory architecture designed for OpenClaw agents:

- **Hot layer**: `MEMORY.md` and `short-term.md` loaded into context every session
- **Warm layer**: `memory/**/*.md` files searchable via Fold
- **Cold layer**: raw session transcripts (JSONL), never lost, convertible to searchable markdown

The skill includes scripts for recall, remembering, and automatic session conversion. It replaces your existing memory system entirely.

#### Install the skill

Clone or copy the `fold-memory` skill from the Fold repository:

```bash
# From the Fold repo
cp -r skills/fold-memory /path/to/your/skills/

# Or clone just the skill
git clone --depth 1 --filter=blob:none --sparse \
  https://github.com/1p-dev/fold-community.git /tmp/fold-skill
cd /tmp/fold-skill && git sparse-checkout set skills/fold-memory
cp -r skills/fold-memory /path/to/your/skills/
```

The skill is at [`skills/fold-memory/`](https://github.com/1p-dev/fold-community/tree/main/skills/fold-memory) in the Fold repository. Read the `SKILL.md` file for full documentation on the memory architecture, workspace layout, and all available scripts.

#### Set up the workspace

Create the directory structure:

```bash
cd /path/to/workspace

# Create the workspace layout
mkdir -p memory/{concepts/{people,projects,infrastructure},conversations,sessions,dictations,temporal}

# Create bootstrap files
cat > MEMORY.md << 'EOF'
# Memory Index

## People

## Projects

## Infrastructure
EOF

cat > memory/short-term.md << 'EOF'
# Short-Term Memory
EOF
```

#### Configure the agent bootstrap

Add this to your agent's startup instructions (e.g. `AGENTS.md`):

```markdown
## Every Session
1. Read `memory/short-term.md` for recent context
2. Read `MEMORY.md` for the index of important things
3. For recall, use: `scripts/recall.sh "query"`
4. For remembering, write a file then run: `scripts/remember.sh "description" "path"`
```

---

## Step 4: Update MEMORY.md (if human agrees)

If the operator chose Option B, ask whether they would like you to update `MEMORY.md` to reflect the current state of the workspace. This is a good time to populate it with any existing knowledge: current projects, key people, infrastructure details.

`MEMORY.md` should stay slim (100 lines maximum). Each entry is a short blurb linking to a detail file:

```markdown
## Projects
- **Fold**: semantic memory system for dev teams and agents. [details](memory/concepts/projects/fold.md)

## People
- **Alice**: lead engineer, backend focus. [details](memory/concepts/people/alice.md)
```

Only update this file if the human agrees. It is their index of what matters.

---

## Step 5: Start using memory

With everything configured, your agent can now:

**Search past knowledge:**

```bash
scripts/recall.sh "what did we decide about the API schema" 5
```

**Store new memories:**

```bash
# Write the file
cat > memory/conversations/2026-02-13-api-design.md << 'EOF'
# API Design Session

We settled on REST with JSON responses. GraphQL was considered but
the team preferred the simplicity of REST for this project size.
EOF

# Register it (updates short-term.md)
scripts/remember.sh "API design decision: chose REST over GraphQL" \
  "memory/conversations/2026-02-13-api-design.md"
```

**Convert session transcripts:**

```bash
# Convert recent sessions to searchable markdown
scripts/convert-sessions.sh --recent 20
```

**Auto-convert new sessions** (run as a background service):

```bash
# Start the watcher daemon
scripts/session-watcher.sh &

# Or install as a systemd service (see SKILL.md for the unit file)
```

---

## API reference

For agents using Option A (direct API calls), here are the key endpoints:

| Endpoint | Method | Purpose |
|----------|--------|---------|
| `/projects/{id}/memories/search` | POST | Semantic search across all memories |
| `/projects/{id}/context` | POST | AI-ready context for a task |
| `/projects/{id}/memories` | GET | List memories with filters |
| `/projects/{id}/reindex` | POST | Trigger a reindex after changes |
| `/health` | GET | Health check (no auth required) |

All endpoints except `/health` require `Authorization: Bearer <token>`.

For full API documentation, see [API Reference](./API-Reference.md).

---

## Troubleshooting

**Fold is not indexing new files**: check that the memory directory is mounted into the Fold container (if using Docker) and that the filesystem watcher is running. You can trigger a manual reindex with `POST /projects/{id}/reindex`.

**Search returns no results**: verify the project ID is correct and that the project has been indexed at least once. Run `GET /projects/{id}` to check the project status.

**Authentication errors**: confirm your token starts with `fold_` and has not been revoked. See [Users and API Keys](./Users-and-API-Keys.md#troubleshooting).

**Session conversion produces empty files**: sessions with fewer than three meaningful messages are skipped by default. This is intentional (filters noise).

---

## Next steps

- [fold-memory SKILL.md](https://github.com/1p-dev/fold-community/blob/main/skills/fold-memory/SKILL.md) for full skill documentation
- [MCP Tools Reference](./MCP-Tools-Reference.md) if your agent connects via MCP instead of REST
- [Configuration](./Configuration.md) for advanced Fold settings
- [Core Concepts](./Core-Concepts.md) for how memories, embeddings, and the knowledge graph work
