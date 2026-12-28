# Getting Started with Fold

Get Fold running in minutes. Choose your path: **Docker** (recommended) or **local development**.

---

## Prerequisites

### For Docker Setup (Recommended)
- Docker and Docker Compose installed
- At least one LLM API key (Gemini free tier is recommended)
- 2GB+ free disk space

### For Local Development
- Rust 1.75+ ([install](https://rustup.rs/))
- SQLite 3 (usually pre-installed)
- Docker (for Qdrant only)
- At least one LLM API key

---

## Option 1: Pre-built Images (Recommended)

Pre-built images are available from GitHub Container Registry. This is the fastest way to get started, with no Rust compilation required.

### Step 1: Pull the Images

```bash
docker pull ghcr.io/1p-dev/fold-community:latest
docker pull ghcr.io/1p-dev/fold-community-ui:latest  # Optional: Web UI
```

### Step 2: Create Your Environment File

For a new install only (`cat > .env` replaces an existing `.env`; if you already have one, add the generated `ADMIN_BOOTSTRAP_TOKEN=...` line to it instead). Generate a random `ADMIN_BOOTSTRAP_TOKEN` and write your `.env` file (replace the LLM key placeholder with your own key):

```bash
ADMIN_BOOTSTRAP_TOKEN=$(head -c 512 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9' | cut -c1-32)
cat > .env <<EOF
# Required (generated randomly above)
ADMIN_BOOTSTRAP_TOKEN=$ADMIN_BOOTSTRAP_TOKEN

# LLM Provider (pick at least one)
GOOGLE_API_KEY=your-gemini-api-key
# OPENROUTER_API_KEY=your-openrouter-key
# OPENAI_API_KEY=your-openai-key

# Optional: Auth Provider (skip for local dev)
# AUTH_PROVIDER_GOOGLE_TYPE=oidc
# AUTH_PROVIDER_GOOGLE_DISPLAY_NAME=Google
# ... etc (see Configuration section)
EOF
```

**Getting API keys:**
- **Gemini** (free): https://aistudio.google.com/app/apikey
- **OpenRouter** (has free models): https://openrouter.ai/
- **OpenAI**: https://platform.openai.com/api-keys

### Step 3: Create docker-compose.yml

```yaml
services:
  fold:
    image: ghcr.io/1p-dev/fold-community:latest
    ports:
      - "8765:8765"
    environment:
      - GOOGLE_API_KEY=${GOOGLE_API_KEY}
      - QDRANT_URL=http://qdrant:6334
      - ADMIN_BOOTSTRAP_TOKEN=${ADMIN_BOOTSTRAP_TOKEN}
    volumes:
      - fold-data:/data
    depends_on:
      - qdrant

  qdrant:
    image: qdrant/qdrant:latest
    environment:
      - QDRANT__TELEMETRY_DISABLED=true
    ports:
      - "6333:6333"
      - "6334:6334"
    volumes:
      - qdrant-data:/qdrant/storage

  # Optional: Web UI
  fold-ui:
    image: ghcr.io/1p-dev/fold-community-ui:latest
    ports:
      - "80:80"
    environment:
      - VITE_API_URL=http://localhost:8765

volumes:
  fold-data:
  qdrant-data:
```

### Step 4: Start Fold

```bash
docker compose up -d
docker compose logs -f fold    # View logs
curl http://localhost:8765/health  # Check health
```

Services start on:
- Fold: `http://localhost:8765`
- Qdrant: `http://localhost:6333` (REST), `http://localhost:6334` (gRPC)

### Step 5: Create Admin User

```bash
# Load the generated ADMIN_BOOTSTRAP_TOKEN from .env and bootstrap the first admin
# (works once, while no admin user exists)
ADMIN_BOOTSTRAP_TOKEN=$(grep -E '^ADMIN_BOOTSTRAP_TOKEN=' .env | cut -d= -f2-)
curl -X POST http://localhost:8765/auth/bootstrap \
  -H "Content-Type: application/json" \
  -d "{\"token\":\"$ADMIN_BOOTSTRAP_TOKEN\",\"email\":\"admin@example.com\",\"name\":\"Admin\"}"

# Response (200 OK):
# {
#   "user_id": "<uuid>",
#   "api_token": "fold_<8-char-prefix>_<32-char-secret>",
#   "message": "Admin user created successfully"
# }
```

Save `api_token` from the response — it is shown once and is a working admin API token for API calls and MCP setup.

### Step 6: Create Additional API Tokens (Optional)

Use the `api_token` returned by bootstrap (or any unrestricted admin API token; non-admin users create tokens from a signed-in browser session) to mint additional named tokens:

```bash
# Create an API token for API/MCP access
curl -X POST http://localhost:8765/auth/tokens \
  -H "Authorization: Bearer $ADMIN_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "my-api-token"
  }'

# Response (200 OK) includes: { "id": "...", "name": "my-api-token", "token": "fold_...", "token_prefix": "...", ... }
```

Save this token: you will need it for API calls and MCP setup.

---

## Option 2: Build from Source

> **Note:** Building from source requires compiling Rust, which can take 30+ minutes depending on your machine. Use the pre-built images above for faster setup.

For development or if you need to modify the code.

### Step 1: Clone the Repository

```bash
git clone https://github.com/1p-dev/fold-community.git
cd fold-community  # Navigate to the Rust server
```

### Step 2: Create Environment File

```bash
cp .env.example .env
# Generate a random bootstrap token and print the line to put in .env
ADMIN_BOOTSTRAP_TOKEN=$(head -c 512 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9' | cut -c1-32)
echo "ADMIN_BOOTSTRAP_TOKEN=$ADMIN_BOOTSTRAP_TOKEN"
nano .env
```

Set at minimum (using the generated `ADMIN_BOOTSTRAP_TOKEN` above):
```bash
GOOGLE_API_KEY=your-gemini-key
DATABASE_PATH=./data/fold.db
QDRANT_URL=http://localhost:6334
```

### Step 3: Start Qdrant (Docker)

```bash
# In one terminal, start just Qdrant
docker run -p 6334:6334 -e QDRANT__TELEMETRY_DISABLED=true qdrant/qdrant
```

### Step 4: Build and Run Fold

```bash
# In another terminal
cargo run

# Or with auto-reload (requires `cargo install cargo-watch`)
cargo watch -x run
```

Server runs at `http://localhost:8765`.

### Step 5: Bootstrap Admin & Create Token

Same as Docker setup (Steps 5–6 above).

---

## Option 3: Web UI

A React-based web interface is available at [fold-community-ui](https://github.com/1p-dev/fold-community-ui).

### Pre-built Image (Recommended)

```bash
docker pull ghcr.io/1p-dev/fold-community-ui:latest

# Run with your Fold API URL
docker run -d -p 80:80 -e VITE_API_URL=http://localhost:8765 ghcr.io/1p-dev/fold-community-ui:latest
```

The `VITE_API_URL` is configured at container startup (runtime), so you can change it without rebuilding the image.

### Build from Source

```bash
git clone https://github.com/1p-dev/fold-community-ui.git
cd fold-community-ui

# With Docker Compose
docker compose up -d --build

# Or local development
npm install && npm run dev
```

Opens at `http://localhost:5173` (dev) or `http://localhost:80` (Docker)

---

## First Steps: Create a Project

You can create projects from local directories or connect to GitHub repositories.

> **Fold 0.6.3 and earlier skip every folder named `packages` inside a project.** Nothing inside one is indexed, and no setting changes that. 0.6.4 and later index them, apart from installed dependencies.

### Option A: Local Directory Project

```bash
# Create a project pointing to a local directory
curl -X POST http://localhost:8765/projects \
  -H "Authorization: Bearer YOUR_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "My Project",
    "slug": "my-project",
    "description": "My awesome project",
    "provider": "local",
    "root_path": "/path/to/your/project"
  }'

# Response includes: { "id": "proj_abc123" }
```

### Option B: GitHub Repository Project

Get a GitHub personal access token: https://github.com/settings/tokens

> **Branch:** Confirm the correct branch before creating the project. Repositories may use `main`, `master`, `develop`, or another default. Check the repository's settings or ask the user if unsure.

```bash
# Create a project connected to GitHub
curl -X POST http://localhost:8765/projects \
  -H "Authorization: Bearer YOUR_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "My Project",
    "slug": "my-project",
    "description": "My awesome project",
    "provider": "github",
    "root_path": "/path/to/clone/location",
    "remote_owner": "your-username",
    "remote_repo": "your-repo-name",
    "remote_branch": "main",
    "access_token": "ghp_your_github_token"
  }'
```

Fold will:
1. Clone and index all files from that branch
2. Generate semantic summaries for existing commits
3. Register a webhook to auto-index future pushes

### Trigger Indexing

```bash
# Trigger project indexing
curl -X POST http://localhost:8765/projects/my-project/sync \
  -H "Authorization: Bearer YOUR_API_TOKEN"
```

### Search Your Codebase

```bash
# Try a semantic search
curl -X POST http://localhost:8765/projects/my-project/search \
  -H "Authorization: Bearer YOUR_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "query": "How do we handle authentication?",
    "limit": 5
  }'
```

You should get back related code files, commits, and any decisions/sessions about authentication.

---

## Connecting Claude Code (Next Step)

Once Fold is running with your repos indexed, connect it to Claude Code for AI-assisted development.

### Step 1: Get Your API Token

You already created one above. If not (using an unrestricted admin API token, or create one from a signed-in browser session in the UI):

```bash
curl -X POST http://localhost:8765/auth/tokens \
  -H "Authorization: Bearer $ADMIN_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name": "claude-code"}'
```

### Step 2: Add Fold to Claude Code

**Option A: Via CLI (recommended)**

```bash
claude mcp add -t http -s user fold http://localhost:8765/mcp \
  --header "Authorization: Bearer fold_YOUR_TOKEN_HERE"
```

**Option B: Manual Config**

Edit `~/.claude/settings.json`:

```json
{
  "mcpServers": {
    "fold": {
      "url": "http://localhost:8765/mcp",
      "headers": {
        "Authorization": "Bearer fold_YOUR_TOKEN_HERE"
      }
    }
  }
}
```

Then restart Claude Code.

### Step 3: Run `fold setup`

Ask Claude to run `fold setup` in your project directory. This calls the `setup` MCP tool, which configures Fold for your project: it detects your codebase, gathers stats, and generates agent configuration sections for your instructions file (CLAUDE.md, .cursorrules, etc.).

```
Claude: "fold setup"
→ Configures semantic search and memory workflows
→ Adds Fold sections to your agent config
→ Only needed once per project
```

### Step 4: Use Fold in Claude Code

Now you can ask Claude questions about your codebase:

```
Claude: Search for authentication patterns
→ Uses Fold MCP tools
→ Finds related code + decisions + sessions
→ Understands your architecture

Claude: Implement a user export feature
→ Searches Fold for existing export patterns
→ Gets your architectural decisions
→ Writes code matching your style
```

---

## Verify Installation

Check that everything is working:

```bash
# Health check
curl http://localhost:8765/health
# Response: { "status": "healthy" }

# Check Qdrant connection
curl http://localhost:6333/health
# Response: { "status": "ok" }

# List projects (requires auth)
curl http://localhost:8765/projects \
  -H "Authorization: Bearer YOUR_API_TOKEN"
```

---

## Troubleshooting

### Port Already in Use

If 8765 is taken:

```bash
# Docker: Edit docker-compose.yml
# Change "8765:8765" to "9000:8765"

# Local: Edit .env
PORT=9000
```

### Qdrant Connection Failed

```bash
# Make sure Qdrant is running
docker ps | grep qdrant

# If not, start it
docker run -p 6334:6334 -e QDRANT__TELEMETRY_DISABLED=true qdrant/qdrant
```

### Database Locked / SQLite Error

```bash
# Check if database file exists
ls -la data/fold.db

# If corrupted, backup and delete
mv data/fold.db data/fold.db.bak
# Fold will create a new database on next run

# Apply migrations manually
# (Usually happens automatically)
```

### API Token Issues

```bash
# Verify your token works
curl http://localhost:8765/auth/me \
  -H "Authorization: Bearer fold_YOUR_TOKEN"

# If 401, token is invalid or expired
# Create a new one using the bootstrap admin
```

---

## Next Steps

- **[Configuration](./Configuration.md)** — Configure auth providers, LLM fallback, git webhooks
- **[Core Concepts](./Core-Concepts.md)** — Understand memories, vectors, and the graph
- **[API Reference](./API-Reference.md)** — Full REST API documentation
- **[MCP Tools](./MCP-Tools-Reference.md)** — Use Fold with Claude Code and other AI agents
