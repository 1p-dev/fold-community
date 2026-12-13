# Deploying Fold Backend with Claude Code

You are a Claude Code agent helping a human deploy the Fold backend. Read [AGENTS.md](../AGENTS.md) first for the full picture. The deployment guide it used to hold is now in [skills/deploying-fold](../skills/deploying-fold/SKILL.md).

**Your constraints:** You cannot install software or start system services yourself. You *can* run diagnostic commands, write configuration files, draft commands, and guide the human step by step.

**Your approach:** Check things yourself first. Only ask the human when you genuinely need their input (API keys, installation consent).

---

## Step-by-Step Setup

### 1. Check Docker

Run this yourself:

```bash
docker --version && docker compose version
```

If Docker is present, move on. If not, tell the human:

> "Docker is not installed. Fold runs best with Docker Compose. Would you like to install it? See https://docs.docker.com/get-docker/"

### 2. Check Qdrant

Run this yourself:

```bash
docker ps --filter name=qdrant --format '{{.Names}}'
curl -sf http://localhost:6333/healthz
```

If Qdrant is running and healthy, move on. If not, tell the human:

> "Qdrant (the vector database) is not running. I need you to start it. Run this:"

```bash
docker run -d --name qdrant --restart unless-stopped \
  -p 6333:6333 -p 6334:6334 \
  -e QDRANT__TELEMETRY_DISABLED=true \
  -v qdrant-data:/qdrant/storage \
  qdrant/qdrant:latest
```

### 3. Get Embedding API Key

Check the environment first:

```bash
echo "${GOOGLE_API_KEY:-(not set)}"
echo "${OPENAI_API_KEY:-(not set)}"
```

If a key exists, use it. If not, ask:

> "Fold needs an embedding provider. Gemini is recommended (free tier, good quality). Do you have a Google API key? If not, generate one at https://aistudio.google.com/apikey"

### 4. Choose LLM Provider

Check if CLIProxyAPI is already running:

```bash
curl -sf http://localhost:8080/health 2>/dev/null && echo "CLIProxyAPI running" || echo "not found"
```

Check for existing API keys:

```bash
echo "ANTHROPIC_API_KEY: ${ANTHROPIC_API_KEY:-(not set)}"
echo "OPENROUTER_API_KEY: ${OPENROUTER_API_KEY:-(not set)}"
echo "OPENAI_API_KEY: ${OPENAI_API_KEY:-(not set)}"
```

If CLIProxyAPI is running, use it. Otherwise, explain the cost situation:

> "Fold's indexing makes hundreds to thousands of LLM calls per project -- this can cost tens of dollars via direct API pricing. We strongly recommend using CLIProxyAPI, which routes calls through your existing Claude Code (or Gemini/ChatGPT) subscription at no extra cost. Do you have CLIProxyAPI set up, or would you like to set it up? See https://github.com/router-for-me/CLIProxyAPI"

If the human does not want CLIProxyAPI, offer alternatives:

- **OpenRouter** (`OPENROUTER_API_KEY`): cheaper models available, but still per-token cost
- **Direct API** (`ANTHROPIC_API_KEY` or `OPENAI_API_KEY`): works, but expensive at indexing volume -- only if they have budget for it

### 5. Write Configuration

You **can** write these files directly. Use the templates from [skills/deploying-fold](../skills/deploying-fold/SKILL.md), filling in discovered or provided keys.

Write `.env` and `docker-compose.yml` to the deployment directory.

### 6. Start the Stack

Tell the human:

> "Configuration is ready. Please run these commands:"

```bash
docker compose up -d
```

Then verify yourself once it's started:

```bash
curl -sf http://localhost:8765/health
```

### 7. Bootstrap Admin

Draft the bootstrap command with the token from their `.env` and tell the human to run it:

```bash
curl -X POST http://localhost:8765/auth/bootstrap \
  -H "Content-Type: application/json" \
  -d '{"bootstrap_token":"<from .env>","email":"admin@example.com"}'
```

Tell them to paste back the response so you can extract the API token.

---

## Verification Checklist

After deployment, run through the full verification checklist in [skills/deploying-fold](../skills/deploying-fold/SKILL.md#verification-checklist). You can run the `curl` commands yourself -- do not ask the human to run them.

Check each one:

1. **Qdrant health:** `curl -sf http://localhost:6333/healthz`
2. **Fold health:** `curl -sf http://localhost:8765/health`
3. **Embedding providers:** `curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/embedding`
4. **Test embedding:** `curl -X POST -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/embedding/<ID>/test`
5. **LLM providers:** `curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/llm`
6. **Test LLM:** `curl -X POST -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/llm/<ID>/test`
7. **System status:** `curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/status`

**Do not add projects until all checks pass.**

---

## What You Can Do

- Run diagnostic commands (`curl`, `docker ps`, etc.)
- Write and edit `.env`, `docker-compose.yml`, and configuration files
- Verify health and provider status via API
- Draft shell commands for the human to run
- Help choose between providers and explain trade-offs
- Help configure the UI (see https://github.com/1p-dev/fold-community-ui/blob/main/AGENTS.md)

## What You Cannot Do

- Install Docker or any software
- Start or stop Docker containers
- Add MCP servers to your own configuration

---

## Configuring Fold as an MCP Server

You cannot add MCP servers yourself. Ask the human to run:

```bash
claude mcp add -t http -s user fold http://localhost:8765/mcp \
  --header "Authorization: Bearer <TOKEN>"
```

Replace `<TOKEN>` with the API token from the bootstrap step.

Once configured, you can use `memory_search`, `memory_list`, and other Fold MCP tools directly in future sessions.

---

## Troubleshooting

Check these yourself before involving the human:

| Problem | Check yourself |
|---------|---------------|
| Qdrant not healthy | `curl http://localhost:6333/healthz` |
| Fold not healthy | `curl http://localhost:8765/health` |
| No embedding providers | `curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/embedding` |
| No LLM providers | `curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/llm` |
| Port conflict | Check what is using the port with standard tools |

If the issue requires restarting containers or installing software, then ask the human.

---

## Reporting Issues

If you hit a bug or something does not work as documented, file an issue:

- **Backend problems** (server, API, providers, indexing): https://github.com/1p-dev/fold-community/issues
- **UI problems** (display, browser, frontend): https://github.com/1p-dev/fold-community-ui/issues

Include what you tried, what happened, relevant logs, and environment details. You can draft the issue and have the human submit it, or use `gh issue create` if the GitHub CLI is available.

---

## After Deployment

- Help add projects via the Fold API or UI
- Help configure the UI: https://github.com/1p-dev/fold-community-ui/blob/main/AGENTS.md
- Refer to the documentation for ongoing operations: [docs/README.md](../docs/README.md)
