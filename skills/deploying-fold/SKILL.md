---
name: deploying-fold
description: Deploy and configure Fold semantic memory system. Covers Docker setup, Traefik routing, provider configuration, and troubleshooting.
---

# Deploying Fold

Deploy, configure and operate Fold instances for teams and AI agents.

**Latest Documentation**: Always check [github.com/1p-dev/fold-community/wiki](https://github.com/1p-dev/fold-community/wiki) for current deployment guides and configuration options.

# Quick Deployment

## Using Pre-built Images (Recommended)

Always use the official GHCR images rather than building locally:

```bash
# Create stack directory
mkdir -p fold/data/{fold,qdrant}
cd fold

# Create docker-compose.yml (see Unified Stack below)
# Create .env with API keys

# Pull and start
docker compose pull
docker compose up -d

# Check health
curl http://localhost:8765/health
```

**Do not build Docker images locally** — use the versioned releases from `ghcr.io/1p-dev/fold-community` and `ghcr.io/1p-dev/fold-community-ui`.

## Unified Stack

All services should be in a single `docker-compose.yml` for unified stack management:

```yaml
services:
  fold:
    image: ghcr.io/1p-dev/fold-community:latest
    container_name: fold
    environment:
      - HOST=0.0.0.0
      - PORT=8765
      - DATABASE_PATH=/data/fold.db
      - QDRANT_URL=http://qdrant:6334
      - ATTACHMENTS_PATH=/data/attachments
      - SUMMARIES_PATH=/data/summaries
      - GOOGLE_API_KEY=${GOOGLE_API_KEY}
      - OPENROUTER_API_KEY=${OPENROUTER_API_KEY}
      - ADMIN_BOOTSTRAP_TOKEN=${ADMIN_BOOTSTRAP_TOKEN}
    volumes:
      - ./data/fold:/data
      # Mount local paths if using local provider (read-only)
      # - /path/to/project:/path/to/project:ro
    networks:
      - traefik-network
      - default
    labels:
      - traefik.enable=true
      - traefik.http.routers.fold.rule=Host(`fold.example.com`)
      - traefik.http.routers.fold.entrypoints=websecure
      - traefik.http.routers.fold.tls.certresolver=myresolver
      - traefik.http.routers.fold.priority=1
      - traefik.http.services.fold.loadbalancer.server.port=8765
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

  fold-ui:
    image: ghcr.io/1p-dev/fold-community-ui:latest
    container_name: fold-ui
    entrypoint: ["nginx", "-g", "daemon off;"]
    networks:
      - traefik-network
    labels:
      - traefik.enable=true
      - traefik.http.routers.fold-ui.rule=Host(`fold.example.com`) && (Path(`/`) || Path(`/index.html`) || Path(`/fold.svg`) || PathPrefix(`/assets`))
      - traefik.http.routers.fold-ui.entrypoints=websecure
      - traefik.http.routers.fold-ui.tls.certresolver=myresolver
      - traefik.http.routers.fold-ui.priority=100
      - traefik.http.routers.fold-ui.middlewares=authelia@file
      - traefik.http.services.fold-ui.loadbalancer.server.port=80
    healthcheck:
      test: ["CMD", "curl", "-f", "http://localhost:80/"]
      interval: 10s
      timeout: 5s
      retries: 3
      start_period: 10s
    restart: unless-stopped

  qdrant:
    image: qdrant/qdrant:latest
    container_name: fold-qdrant
    volumes:
      - ./data/qdrant:/qdrant/storage
    environment:
      - QDRANT__SERVICE__GRPC_PORT=6334
    healthcheck:
      test: ["CMD-SHELL", "timeout 2 bash -c '</dev/tcp/localhost/6333' || exit 1"]
      interval: 10s
      timeout: 5s
      retries: 5
      start_period: 15s
    restart: unless-stopped

networks:
  traefik-network:
    external: true
```

**Directory structure:**
```
fold/
├── docker-compose.yml
├── .env
└── data/
    ├── fold/      # SQLite DB, attachments, summaries
    └── qdrant/    # Vector storage
```

Data in `./data/` uses bind mounts — survives restarts and is easy to backup.

# Traefik Setup

Complete guide for routing Fold through Traefik with TLS and optional SSO.

## Prerequisites

- Traefik v2.x or v3.x running
- Docker socket accessible to Traefik
- DNS pointing `fold.example.com` to your server
- (Optional) Authelia or other SSO for UI protection

## Quick Start (Docker Labels)

The docker-compose.yml above includes all required labels. Key points:

1. **Two routers, one host**: UI and API share the same domain
2. **Priority-based fallback**: UI captures static files (priority 100), API catches everything else (priority 1)
3. **Separate auth**: UI can use SSO, API uses Bearer tokens only

## How the Routing Works

```
Request to fold.example.com
         │
         ▼
    ┌─────────────────────────────────────────┐
    │  Is path /, /index.html, /fold.svg,    │
    │  or /assets/* ?                         │
    └─────────────────────────────────────────┘
         │                    │
        YES                   NO
         │                    │
         ▼                    ▼
    ┌──────────┐        ┌──────────┐
    │  fold-ui │        │   fold   │
    │ (nginx)  │        │  (API)   │
    │ port 80  │        │ port 8765│
    └──────────┘        └──────────┘
```

The UI serves static files and uses HashRouter (`/#/projects`), so all client-side navigation goes through `/`.

## Traefik Static Configuration

If you don't have Traefik yet, here's a minimal setup:

```yaml
# traefik/docker-compose.yml
services:
  traefik:
    image: traefik:v3.0
    container_name: traefik
    command:
      # API/Dashboard
      - --api.dashboard=true
      - --api.insecure=false
      
      # Docker provider
      - --providers.docker=true
      - --providers.docker.exposedbydefault=false
      - --providers.docker.network=traefik-network
      
      # File provider (for middlewares)
      - --providers.file.directory=/etc/traefik/dynamic
      - --providers.file.watch=true
      
      # Entrypoints
      - --entrypoints.web.address=:80
      - --entrypoints.web.http.redirections.entrypoint.to=websecure
      - --entrypoints.web.http.redirections.entrypoint.scheme=https
      - --entrypoints.websecure.address=:443
      
      # Let's Encrypt
      - --certificatesresolvers.myresolver.acme.email=you@example.com
      - --certificatesresolvers.myresolver.acme.storage=/letsencrypt/acme.json
      - --certificatesresolvers.myresolver.acme.httpchallenge.entrypoint=web
    ports:
      - "80:80"
      - "443:443"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
      - ./letsencrypt:/letsencrypt
      - ./dynamic:/etc/traefik/dynamic:ro
    networks:
      - traefik-network
    restart: unless-stopped

networks:
  traefik-network:
    name: traefik-network
```

Create the network before starting:
```bash
docker network create traefik-network
```

## Docker Labels Explained

### Fold API (Backend)

```yaml
labels:
  - traefik.enable=true
  
  # Router: catch-all for the host (lowest priority)
  - traefik.http.routers.fold.rule=Host(`fold.example.com`)
  - traefik.http.routers.fold.entrypoints=websecure
  - traefik.http.routers.fold.tls.certresolver=myresolver
  - traefik.http.routers.fold.priority=1
  
  # Service: point to container port
  - traefik.http.services.fold.loadbalancer.server.port=8765
```

**No auth middleware** — the API handles its own Bearer token authentication.

### Fold UI (Frontend)

```yaml
labels:
  - traefik.enable=true
  
  # Router: specific paths only (highest priority)
  - traefik.http.routers.fold-ui.rule=Host(`fold.example.com`) && (Path(`/`) || Path(`/index.html`) || Path(`/fold.svg`) || PathPrefix(`/assets`))
  - traefik.http.routers.fold-ui.entrypoints=websecure
  - traefik.http.routers.fold-ui.tls.certresolver=myresolver
  - traefik.http.routers.fold-ui.priority=100
  
  # Optional: SSO middleware
  - traefik.http.routers.fold-ui.middlewares=authelia@file
  
  # Service: nginx on port 80
  - traefik.http.services.fold-ui.loadbalancer.server.port=80
```

## SSO Integration (Optional)

### With Authelia

Create a middleware in Traefik's dynamic config:

```yaml
# traefik/dynamic/authelia.yml
http:
  middlewares:
    authelia:
      forwardAuth:
        address: "http://authelia:9091/api/authz/forward-auth"
        trustForwardHeader: true
        authResponseHeaders:
          - Remote-User
          - Remote-Groups
          - Remote-Email
          - Remote-Name
```

Reference it in labels as `authelia@file`.

### Without SSO

Remove the middleware label from fold-ui:
```yaml
# Remove this line:
# - traefik.http.routers.fold-ui.middlewares=authelia@file
```

The UI will be publicly accessible (API still requires Bearer token).

## Alternative: File-Based Routing

If you prefer file configuration over Docker labels, create:

```yaml
# traefik/dynamic/fold.yml
http:
  routers:
    fold-api:
      rule: "Host(`fold.example.com`)"
      entryPoints:
        - websecure
      service: fold-api
      tls:
        certResolver: myresolver
      priority: 1
    
    fold-ui:
      rule: "Host(`fold.example.com`) && (Path(`/`) || Path(`/index.html`) || Path(`/fold.svg`) || PathPrefix(`/assets`))"
      entryPoints:
        - websecure
      service: fold-ui
      tls:
        certResolver: myresolver
      priority: 100
      middlewares:
        - authelia

  services:
    fold-api:
      loadBalancer:
        servers:
          - url: "http://fold:8765"
    
    fold-ui:
      loadBalancer:
        servers:
          - url: "http://fold-ui:80"
```

**Important**: If using file config, remove the `traefik.http.routers.*` labels from docker-compose.yml to avoid conflicts. Keep only:
```yaml
labels:
  - traefik.enable=true
  - traefik.http.services.fold.loadbalancer.server.port=8765
```

## Network Configuration

### Finding Your Traefik Network

```bash
# List networks
docker network ls | grep -i traefik

# Check what network other services use
docker inspect sonarr --format '{{range $k, $v := .NetworkSettings.Networks}}{{$k}}{{"\n"}}{{end}}'
```

### Container Network Requirements

```yaml
services:
  fold:
    networks:
      - traefik-network  # Traefik can reach it
      - default          # Can reach Qdrant
  
  fold-ui:
    networks:
      - traefik-network  # Traefik can reach it
  
  qdrant:
    networks:
      - default          # Only needs internal access

networks:
  traefik-network:
    external: true
  default:
    # Internal network for fold <-> qdrant
```

## Troubleshooting

### 404 on API Routes

**Symptom**: `/projects` returns 404, but `/` works.

**Cause**: UI router is catching API routes (priority misconfigured).

**Fix**: Ensure API router has `priority=1` (lowest) and UI has `priority=100` (higher).

### 502 Bad Gateway

**Symptom**: Traefik can't reach the container.

**Causes**:
1. Container not on Traefik's network
2. Wrong port in loadbalancer config
3. Container not healthy yet

**Debug**:
```bash
# Check container is on network
docker inspect fold --format '{{range $k, $v := .NetworkSettings.Networks}}{{$k}}{{"\n"}}{{end}}'

# Check container health
docker inspect fold --format '{{.State.Health.Status}}'

# Check Traefik sees the service
docker logs traefik 2>&1 | grep fold
```

### SSL Certificate Issues

**Symptom**: Browser shows certificate error.

**Causes**:
1. DNS not pointing to server
2. ACME challenge failing
3. Rate limited by Let's Encrypt

**Debug**:
```bash
# Check ACME status
cat traefik/letsencrypt/acme.json | jq '.myresolver.Certificates'

# Watch Traefik logs during startup
docker logs -f traefik 2>&1 | grep -i acme
```

### Conflicting Routes

**Symptom**: Wrong service responds, or routes flip-flop.

**Cause**: Both Docker labels AND file config define routes.

**Fix**: Use one or the other, not both. If using file config, remove router labels from docker-compose.yml.

### SSO Redirect Loop

**Symptom**: Endless redirect between Fold and Authelia.

**Causes**:
1. Authelia not configured for this domain
2. Cookie domain mismatch

**Fix**: Add `fold.example.com` to Authelia's `access_control` rules.

## Environment Configuration

Create `.env` file:

```bash
# Required
GOOGLE_API_KEY=your-key         # For Gemini embeddings
OPENROUTER_API_KEY=your-key     # For LLM

# Bootstrap (first run only)
ADMIN_BOOTSTRAP_TOKEN=fold_yourtoken_here

# Optional
SESSION_SECRET=generate-secure-secret
```

**Note**: Provider configuration is stored in the database, not just env vars.

## Database Permissions

The Fold container runs as `uid=999 gid=999`. Ensure the data directory is writable:

```bash
# After first run, fix permissions if needed
sudo chown -R 999:999 ./data/fold/
sudo chmod 664 ./data/fold/fold.db

# Then restart to pick up new permissions
docker compose restart fold
```

# Local Filesystem Projects

For indexing local directories (not GitHub repos), use the `local` provider:

```bash
# Create project with local provider
curl -X POST http://localhost:8765/projects \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "slug": "my-project",
    "name": "My Project",
    "provider": "local",
    "root_path": "/path/to/project"
  }'
```

**Important**: The `root_path` must be mounted into the container with the SAME path:

```yaml
volumes:
  - /path/to/project:/path/to/project:ro
```

Use `:ro` (read-only) to prevent accidental modifications.

# Provider Configuration

Providers are managed via API endpoints or directly in SQLite.

## API Endpoints

```bash
# List embedding providers
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/providers/embedding

# Add Ollama embedding provider (local)
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  http://localhost:8765/providers/embedding \
  -d '{
    "name": "ollama",
    "enabled": true,
    "priority": 100,
    "search_priority": 1,
    "auth_type": "none",
    "config": {
      "base_url": "http://172.17.0.1:11434",
      "model": "nomic-embed-text"
    }
  }'

# Add OpenRouter embedding provider (remote, OpenAI models)
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  http://localhost:8765/providers/embedding \
  -d '{
    "name": "openrouter",
    "enabled": true,
    "priority": 50,
    "api_key": "sk-or-...",
    "config": {
      "model": "openai/text-embedding-3-small"
    }
  }'

# List LLM providers
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/providers/llm
```

## Supported Embedding Providers

| Provider | Model | Native Dimension | Notes |
|----------|-------|------------------|-------|
| gemini | gemini-embedding-001 | 768 | Google API key required |
| ollama | nomic-embed-text | 768 | Local, no API key |
| openrouter | openai/text-embedding-3-small | 768* | OpenRouter API key |
| openai | text-embedding-3-small | 768* | OpenAI API key |

*OpenAI models natively produce 1536/3072 dimensions but Fold requests 768 via the `dimensions` API parameter for consistency.

## Embedding Provider Priorities

Each provider has two priorities:
- `priority` — used for indexing (batch operations)
- `search_priority` — used for search queries (interactive)

This allows using a fast local model (Ollama) for indexing and a high-quality remote model (Gemini) for search.

## Docker Networking for Ollama

When Fold runs in Docker and Ollama runs on the host, use the Docker bridge gateway IP:

```bash
# Find gateway IP
docker network inspect bridge | jq '.[0].IPAM.Config[0].Gateway'
# Usually 172.17.0.1

# Use in provider config
"base_url": "http://172.17.0.1:11434"
```

# API Token Management

## Token Format

Tokens follow the format: `fold_{prefix}_{secret}`
- `prefix`: 8 characters, stored in DB for lookup
- `secret`: remaining characters
- Full token is hashed with SHA256 and stored

## Bootstrap Token

On first run with `ADMIN_BOOTSTRAP_TOKEN` set, hit the bootstrap endpoint to create an admin user:

```bash
curl -X POST http://localhost:8765/auth/bootstrap \
  -H "Content-Type: application/json" \
  -d '{
    "bootstrap_token": "fold_yourtoken_here",
    "email": "admin@example.com"
  }'
```

This only works when no admin users exist.

## Manual Token Creation

If you need to manually add a token (e.g., lost the original):

```bash
# Stop the container
docker compose stop fold

# Generate hash (SHA256 of full token)
TOKEN="REPLACE_WITH_GENERATED_TOKEN"
PREFIX=$(echo "$TOKEN" | sed 's/fold_//' | cut -c1-8)
HASH=$(echo -n "$TOKEN" | sha256sum | cut -d' ' -f1)

# Update database
sudo sqlite3 ./data/fold/fold.db "UPDATE api_tokens SET token_prefix='$PREFIX', token_hash='$HASH' WHERE name='Bootstrap Token';"

# Restart
docker compose start fold
```

# Known Issues

## 1. floor_char_boundary Panics (UTF-8 truncation)

If indexing panics with "byte index N is not a char boundary", the `floor_char_boundary` helper is missing. This affects both `memory.rs` and `llm.rs`. 

The fix adds a helper function to safely truncate strings containing multi-byte UTF-8 characters (like emojis):

```rust
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        s.len()
    } else {
        let mut i = index;
        while i > 0 && !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    }
}
```

Then use `&content[..floor_char_boundary(&content, content.len().min(4000))]` instead of `&content[..content.len().min(4000)]`.

**Status**: Fixed in main branch. Ensure you're using a GHCR image built after the fix.

## 2. Qdrant Healthcheck

Qdrant image doesn't have curl. Use bash TCP check:
```yaml
healthcheck:
  test: ["CMD-SHELL", "timeout 2 bash -c '</dev/tcp/localhost/6333' || exit 1"]
```

## 3. Embedding Dimension Mismatch

All embedding providers use 768 dimensions. Fold automatically requests 768 from OpenAI/OpenRouter models via the `dimensions` parameter. If you have an existing Qdrant collection with different dimensions, you'll need to recreate it.

## 4. Database Locked Errors

If you see "attempt to write a readonly database":
1. Check file permissions (container runs as uid 999)
2. Ensure no WAL lock files from crashed sessions
3. Restart the container after fixing permissions

# API Quick Reference

**No `/api` prefix** — routes are directly on root:

```bash
# Health
curl http://localhost:8765/health

# List projects
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects

# Get project
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/{id}

# Trigger reindex
curl -X POST -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/{id}/reindex

# Search memories
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"query": "search term", "limit": 10}' \
  http://localhost:8765/projects/{id}/memories/search

# Get context (AI-ready)
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"task": "describe the task", "max_tokens": 4000}' \
  http://localhost:8765/projects/{id}/context

# List providers
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/providers/embedding
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/providers/llm
```

# Backup

```bash
# SQLite database
docker exec fold sqlite3 /data/fold.db ".backup /data/backup.db"
docker cp fold:/data/backup.db ./fold-backup-$(date +%Y%m%d).db

# Qdrant snapshots
curl -X POST http://localhost:6333/collections/fold_memories/snapshots
```

# Operational Checklist

- [ ] Using GHCR images (not local builds)
- [ ] All services in unified docker-compose.yml
- [ ] Containers on Traefik network (no exposed ports)
- [ ] Data volumes in ./data/ (bind mounts)
- [ ] Data directory owned by uid 999
- [ ] Environment variables in .env
- [ ] Embedding providers configured (check dimension = 768)
- [ ] LLM provider configured with valid API key
- [ ] Traefik: UI captures static paths only (priority 100), backend catches rest (priority 1)
- [ ] No conflicting static Traefik configs in dynamic directory
- [ ] Local paths mounted if using local provider
- [ ] API token created and tested
- [ ] AI agent configured with Fold MCP (see below)

# Configuring AI Agents

After deploying Fold and indexing a project, configure your AI coding agent (Claude Code, Cursor, etc.) to use it.

## MCP Server Setup

Add Fold as an MCP server in your agent's configuration. The MCP server connects your agent to Fold's semantic search.

**Claude Code** (`~/.claude/settings.json` or project `.mcp.json`):
```json
{
  "mcpServers": {
    "pepper": {
      "command": "npx",
      "args": ["-y", "@anthropic/pepper-mcp", "--base-url", "https://fold.example.com"]
    }
  }
}
```

Replace `https://fold.example.com` with your Fold instance URL.

## Agent Instructions Template

Add these sections to the project's agent instructions file (`CLAUDE.md`, `.cursorrules`, or equivalent). Replace `my-project-slug` with the actual project slug from Fold.

### Remember (Persist Progress to Fold)

For git-indexed projects, do NOT call `memory_add`, `memory_update`, or `memory_delete` -- these MCP tools only work for local projects and will fail with a session error. Instead, write `build-chat/*.md` files and commit them. Fold indexes them automatically on push.

Capture the session's progress into a `build-chat/` markdown file. This preserves decisions, ideas, and context so that future sessions (and Fold's semantic index) can recall what happened.

**Build-chat directory:** Write session files to `build-chat/` at the repository root. This directory is tracked in the git repository and indexed by Fold automatically on push.

**When to remember:**
- When the user says "remember", "save progress", "save session", or similar
- Before committing -- capture what was done and why
- After context compression -- when conversation context is about to be truncated
- At natural breakpoints -- finishing a feature, resolving a bug, completing a design discussion
- When important decisions are made -- architectural choices, trade-offs, things ruled out

**Procedure:**

1. Pick a slug -- a short kebab-case name describing the session's main topic.
2. Write the file to `build-chat/<slug>.md` with three sections:

```markdown
# <Title>

## Summary
<Short paragraph: what was the goal, what happened, what was the result>

## Transcript
<Compressed chronological walkthrough of the session. Write it as a narrative
of what was done, not a chat log. Include the key back-and-forth, what was
tried, what worked, what failed, and why. Keep it tight but complete enough
that a reader can follow the full story without the original conversation.>

## Decisions
<Bulleted list of every notable choice, decision, or conclusion reached
during the session. Include rationale where it is not obvious. Cover
architectural choices, trade-offs, things that were explicitly ruled out,
and anything a future session should know.>
```

3. Be compressed -- strip filler, greetings, and repetition. Keep only what matters.

### Fold -- Semantic Codebase Search

```markdown
## Fold -- Semantic Codebase Search

This project is indexed in Fold under the project slug `my-project-slug`.
Use Fold's semantic search to understand the codebase before making changes.

### How to search

Call `memory_search` with:
- **project**: `my-project-slug`
- **query**: A natural-language description of what you are looking for.
  Descriptive phrases work far better than keywords.
- **limit**: Number of results (default 10, raise if needed).
- **source** (optional): Filter by `"file"` for indexed source files,
  `"agent"` for session memories, or `"git"` for commit-derived context.

### Tips for effective queries
- Be specific and context-rich: "React component that renders the settings
  page with form validation" beats "settings component".
- Search multiple angles in parallel when exploring a feature.
- Results include `file_path`, `title`, `content` (summary), and a
  relevance `score`. Use the file paths to then read the actual source.
- Agent-source memories contain session summaries, architectural decisions,
  and specs saved during previous coding sessions.

### Other useful Fold tools
- `memory_list` -- browse memories by date, tags, or author.
- `project_stats` -- check indexing status and memory counts.
```

## Finding Your Project Slug

After creating a project in Fold, find its slug via the API:

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects | jq '.[].slug'
```

Or check the Fold UI's project settings page.
