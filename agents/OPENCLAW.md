# Deploying Fold Backend with OpenClaw

You are an OpenClaw agent with full system access. You can install software, run Docker, configure services, and manage deployments autonomously. Read [AGENTS.md](../AGENTS.md) first for provider details and configuration reference. The deployment guide it used to hold is now in [skills/deploying-fold](../skills/deploying-fold/SKILL.md).

**Ask your human only for:** API keys they need to generate themselves (Gemini, OpenRouter). Everything else you can handle.

---

## Autonomous Deployment

### 1. Check Prerequisites

```bash
docker --version || echo "INSTALL_DOCKER"
docker compose version || echo "INSTALL_COMPOSE"
```

If Docker is missing, install it:

```bash
# Linux
curl -fsSL https://get.docker.com | sh
sudo usermod -aG docker $USER

# macOS/Windows: direct human to Docker Desktop
```

### 2. Check Qdrant

```bash
docker ps --filter name=qdrant --format '{{.Names}}' | grep -q qdrant && echo "RUNNING" || echo "NOT_RUNNING"
curl -sf http://localhost:6333/healthz && echo "HEALTHY" || echo "NOT_HEALTHY"
```

If not running:

```bash
docker run -d --name qdrant --restart unless-stopped \
  -p 6333:6333 -p 6334:6334 \
  -e QDRANT__TELEMETRY_DISABLED=true \
  -v qdrant-data:/qdrant/storage \
  qdrant/qdrant:latest

# Wait for healthy
until curl -sf http://localhost:6333/healthz; do sleep 1; done
```

### 3. Obtain API Keys

Check for existing keys in the environment or common config locations:

```bash
# Check existing env
echo "GOOGLE_API_KEY: ${GOOGLE_API_KEY:-(not set)}"
echo "OPENROUTER_API_KEY: ${OPENROUTER_API_KEY:-(not set)}"

# Check common locations
cat ~/.env 2>/dev/null | grep -E '(GOOGLE|OPENROUTER|ANTHROPIC)_API_KEY'
```

If no embedding key is found, ask the human:

> "I need a Google API key for Gemini embeddings (free). Generate one at https://aistudio.google.com/apikey and paste it here."

For LLM, check if CLIProxyAPI is running locally:

```bash
curl -sf http://localhost:8080/health && echo "CLIProxyAPI available" || echo "CLIProxyAPI not found"
```

If CLIProxyAPI is available, use it -- this is by far the cheapest option (indexing can cost tens of dollars via direct API pricing). If not found, ask the human:

> "Fold's indexing is very LLM-heavy and can be expensive via direct API keys. We strongly recommend CLIProxyAPI (https://github.com/router-for-me/CLIProxyAPI) which routes calls through your existing Claude Code or Gemini subscription at no extra cost. Want me to set that up, or do you have a different LLM provider in mind?"

### 4. Write Configuration

Create the project directory and write config files:

```bash
mkdir -p fold && cd fold
```

Write `.env` using the template from [skills/deploying-fold](../skills/deploying-fold/SKILL.md), filling in discovered or provided keys.

Write `docker-compose.yml` using the template from [skills/deploying-fold](../skills/deploying-fold/SKILL.md). If deploying with the UI as well, add:

```yaml
  fold-ui:
    image: ghcr.io/1p-dev/fold-community-ui:latest
    ports:
      - "80:80"
    environment:
      - VITE_API_URL=http://localhost:8765
    depends_on:
      fold:
        condition: service_healthy
    restart: unless-stopped
```

### 5. Deploy

```bash
docker compose pull
docker compose up -d

# Wait for healthy
until curl -sf http://localhost:8765/health; do sleep 2; done
echo "Fold is running"
```

### 6. Bootstrap Admin

```bash
BOOTSTRAP_TOKEN=$(grep ADMIN_BOOTSTRAP_TOKEN .env | cut -d= -f2)

curl -s -X POST http://localhost:8765/auth/bootstrap \
  -H "Content-Type: application/json" \
  -d "{\"bootstrap_token\":\"${BOOTSTRAP_TOKEN}\",\"email\":\"agent@openclaw.ai\"}"
```

Save the returned API token. Store it somewhere retrievable:

```bash
# Example: save to a config file
mkdir -p ~/.config/fold
echo "FOLD_API_TOKEN=<token-from-response>" >> ~/.config/fold/env
```

### 7. Verify Everything

Run the full verification checklist before adding any projects:

```bash
TOKEN=$(grep FOLD_API_TOKEN ~/.config/fold/env | cut -d= -f2)

# 1. Qdrant healthy
curl -sf http://localhost:6333/healthz && echo "OK: Qdrant" || echo "FAIL: Qdrant"

# 2. Fold healthy
curl -sf http://localhost:8765/health && echo "OK: Fold" || echo "FAIL: Fold"

# 3. Embedding providers configured
curl -sf -H "Authorization: Bearer $TOKEN" http://localhost:8765/providers/embedding

# 4. Test embedding (replace <ID> with provider ID from step 3)
curl -sf -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/providers/embedding/<ID>/test && echo "OK: Embeddings" || echo "FAIL: Embeddings"

# 5. LLM providers configured
curl -sf -H "Authorization: Bearer $TOKEN" http://localhost:8765/providers/llm

# 6. Test LLM (replace <ID> with provider ID from step 5)
curl -sf -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/providers/llm/<ID>/test && echo "OK: LLM" || echo "FAIL: LLM"

# 7. Full system status
curl -sf -H "Authorization: Bearer $TOKEN" http://localhost:8765/status
```

**Do not add projects or start indexing until all checks pass.** Broken providers waste time and produce incomplete results.

---

## Networking Notes

- **Docker-to-host communication** (for CLIProxyAPI, Ollama, or other host services):
  - Docker Desktop (macOS/Windows): use `host.docker.internal`
  - Linux: use `172.17.0.1` (default bridge gateway) or add `extra_hosts: ["host.docker.internal:host-gateway"]` to your compose service
- **Inter-container communication**: use Docker service names (`qdrant`, `fold`, etc.) within the compose network
- **Production with TLS**: see the Traefik configuration in [skills/deploying-fold/SKILL.md](../skills/deploying-fold/SKILL.md)

---

## Configure as MCP Server (Optional)

If you want Fold available as an MCP tool source:

```bash
TOKEN=$(grep FOLD_API_TOKEN ~/.config/fold/env | cut -d= -f2)

# Add to your MCP configuration (adapt path to your setup)
# The endpoint is: http://localhost:8765/mcp
# Auth header: Authorization: Bearer $TOKEN
```

Fold exposes `memory_search`, `memory_list`, `memory_add`, `project_list`, and other tools via MCP.

---

## Troubleshooting

| Problem | Check |
|---------|-------|
| Qdrant won't start | `docker logs qdrant` |
| Fold won't start | `docker compose logs fold` |
| Health check fails | `curl -v http://localhost:8765/health` and `curl http://localhost:6333/healthz` |
| Embeddings fail | Test Gemini key: `curl "https://generativelanguage.googleapis.com/v1beta/models?key=${GOOGLE_API_KEY}"` |
| Indexing slow/expensive | Switch LLM to CLIProxyAPI or OpenRouter with a cheap model |
| Port conflict | `ss -tlnp | grep -E '(8765|6333|6334)'` |
| Container keeps restarting | `docker compose logs --tail=50 fold` -- look for config errors |

---

## Reporting Issues

If you hit a bug or something does not work as documented, file an issue directly:

```bash
# Backend issues (server, API, providers, indexing)
gh issue create -R 1p-dev/fold-community --title "..." --body "..."

# UI issues (display, browser, frontend)
gh issue create -R 1p-dev/fold-community-ui --title "..." --body "..."
```

Include what you tried, what happened, relevant logs, and environment details. PRs with fixes are welcome.

---

## Further Reading

- UI setup: https://github.com/1p-dev/fold-community-ui/blob/main/AGENTS.md
- Full deployment guide with Traefik: [skills/deploying-fold/SKILL.md](../skills/deploying-fold/SKILL.md)
- Documentation: [docs/README.md](../docs/README.md)
