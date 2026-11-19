---
name: deploying-fold
description: "Install and first-run a Fold server: decisions to make, Docker and Qdrant, embedding and LLM provider keys, first admin, and the checks to pass before adding projects. Use when a person or agent wants to deploy Fold, or a fresh install does not work. Trigger on 'deploy fold', 'install fold', 'fold setup', 'fold first run', 'fold docker'."
---

# Deploying Fold

Do the steps in order. Do not add projects or start indexing until every check under "Verification checklist" passes. Once Fold runs, the other skills take over: start at [using-fold](../using-fold/SKILL.md).

## Decide first (or ask your human)

When in doubt, take the recommended default.

1. **Where it runs:** a local machine, a VPS or the cloud; Linux, macOS or Windows all work.
2. **Docker or bare metal:** Docker Compose is recommended. Bare metal works, but you manage Qdrant yourself.
3. **Embedding provider:** Gemini is recommended (free tier, key from https://aistudio.google.com/apikey).
4. **LLM provider for indexing:** see "Indexing cost" below.
5. **The UI:** optional, a separate repository: [fold-ui](https://github.com/1p-dev/fold-ui).
6. **Local only or exposed:** exposed to the internet, put Fold behind a reverse proxy (Traefik is recommended; [docs/deployment.md](../../docs/deployment.md) has the configuration). Everything is secured by API token.

## Install

- Qdrant (the vector database) must run before Fold. Fold connects over gRPC on 6334; the REST port 6333 is for health checks and the dashboard.
- Start from [docker-compose.example.yml](../../docker-compose.example.yml) (image `ghcr.io/1p-dev/fold-community:latest`, Fold on port 8765) and [.env.example](../../.env.example). The compose file starts Qdrant for you and waits for it to be healthy.
- Put at least an embedding key in `.env`: `GOOGLE_API_KEY` for Gemini. Set `ADMIN_BOOTSTRAP_TOKEN` to something random, in the form `fold-<random-string>`.
- If you use a subscription proxy for the LLM (below), add `OPENAI_COMPAT_BASE_URL`, `OPENAI_COMPAT_API_KEY` and `OPENAI_COMPAT_MODEL` to the `fold` service's environment.
- Providers, their priority and fallback: [fold-providers](../fold-providers/SKILL.md).

## Two rules about embeddings

- **All vectors must be 768 dimensions.** Mixing dimensions breaks search entirely.
- **If you change the embedding provider after indexing, you must re-index everything.** Different providers produce incompatible vector spaces even at the same dimension.

## Indexing cost

The first index of a project is extremely LLM-heavy: hundreds to thousands of calls, depending on the codebase. Later updates are much lighter. Through direct API keys it can cost tens of dollars per project. Route the LLM calls through an existing subscription with a proxy such as [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) (an OpenAI-compatible endpoint, set with the `OPENAI_COMPAT_*` variables above), or use a cheap model through OpenRouter (`OPENROUTER_API_KEY`, `OPENROUTER_MODEL`). Use direct Anthropic or OpenAI keys only with a budget.

## Several LLM providers of one type

The `OPENAI_COMPAT_*`, `OPENROUTER_*`, `ANTHROPIC_API_KEY` and `OPENAI_API_KEY` variables each create one provider. For several providers, including two of the same type with different models or endpoints, name each one with `LLM_PROVIDER_<LABEL>_<FIELD>`. `TYPE` is required (`anthropic`, `openai`, `openrouter`, `openai_compat` or `gemini`); `BASE_URL`, `MODEL`, `API_KEY` (optional for `openai_compat`) and `PRIORITY` follow. Fold tries providers in priority order, lowest number first, and falls back on failure.

```bash
LLM_PROVIDER_PRIMARY_TYPE=openai_compat
LLM_PROVIDER_PRIMARY_BASE_URL=http://localhost:8080
LLM_PROVIDER_PRIMARY_API_KEY=anything
LLM_PROVIDER_PRIMARY_MODEL=claude-sonnet-4-20250514
LLM_PROVIDER_PRIMARY_PRIORITY=1

LLM_PROVIDER_FALLBACK_TYPE=openrouter
LLM_PROVIDER_FALLBACK_API_KEY=sk-or-...
LLM_PROVIDER_FALLBACK_MODEL=anthropic/claude-haiku-4.5
LLM_PROVIDER_FALLBACK_PRIORITY=5
```

## First run

```bash
docker compose up -d
# Wait for healthy
curl http://localhost:8765/health

# Bootstrap admin user
curl -X POST http://localhost:8765/auth/bootstrap \
  -H "Content-Type: application/json" \
  -d '{"bootstrap_token":"fold-<your-token>","email":"admin@example.com"}'
```

The bootstrap response returns an API token. **Save it**: every later call needs it.

## Verification checklist

Replace `<TOKEN>` with the API token. Run them yourself; do not ask the human to.

1. **Qdrant is reachable:** `curl http://localhost:6333/healthz` returns `{"title":"qdrant - vectorass engine",...}`.
2. **Fold health:** `curl http://localhost:8765/health` returns `{"status":"healthy","version":"..."}`.
3. **Embedding providers:** `curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/embedding` lists at least one provider with `status: "available"`. If the list is empty or every provider errors, the key is wrong or missing. Then test one: `curl -X POST -H "Authorization: Bearer <TOKEN>" http://localhost:8765/providers/embedding/<PROVIDER_ID>/test`. Fix the key before going on.
4. **LLM providers:** the same on `/providers/llm` and `/providers/llm/<PROVIDER_ID>/test`; at least one provider must be listed.
5. **System status:** `curl -H "Authorization: Bearer <TOKEN>" http://localhost:8765/status` returns the database, Qdrant connectivity, provider health and background job state.

Do not add projects until all five pass: indexing with broken providers wastes time and produces incomplete results.

## Guides for agent platforms

- Claude Code: [agents/CLAUDECODE.md](../../agents/CLAUDECODE.md)
- OpenClaw: [agents/OPENCLAW.md](../../agents/OPENCLAW.md)

For another platform, follow this skill and adapt: Qdrant running, an embedding key set, an LLM provider set, Fold started.

## When it goes wrong

[fold-troubleshooting](../fold-troubleshooting/SKILL.md). Bugs in the server go to https://github.com/1p-dev/fold/issues.
