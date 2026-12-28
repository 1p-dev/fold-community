---
name: fold-providers
description: "Configure Fold's embedding and LLM providers — Gemini, OpenAI, OpenRouter, Anthropic, Ollama. Use when the user wants to set up API keys, change the active model, set provider priority/fallback, or diagnose 'no provider available' errors. Trigger on 'fold provider', 'fold gemini key', 'fold openrouter', 'change fold model', 'embedding provider', 'llm provider', 'fold api key'."
---

# Fold: Providers

Fold has two independent provider stacks:

- **Embedding providers** — produce 768-dim vectors for memories and queries. Required for any indexing or search.
- **LLM providers** — generate the summaries that fill memory content. Required for indexing; not strictly required for raw search.

Both stacks support multi-provider fallback ordered by priority. If the top provider fails (rate limit, network, key invalid), Fold tries the next.

## The 768-dim invariant

**All embeddings must be 768 dimensions.** Fold automatically requests `dimensions=768` from OpenAI/OpenRouter embedding models. Gemini's default text embeddings are already 768. Ollama models must be picked to match. If you ever change this you must drop and rebuild every Qdrant collection — there's no online migration.

## Default setup (most users)

```env
GOOGLE_API_KEY=...          # Gemini for embeddings (free tier is fine)
OPENROUTER_API_KEY=...      # OpenRouter for LLM
OPENROUTER_MODEL=anthropic/claude-haiku-4.5
```

This gives you:
- Embeddings via Gemini `text-embedding-004` (768-dim, free, fast).
- LLM via OpenRouter routed to Claude Haiku (cheap, fast, good enough for summaries).

`GOOGLE_API_KEY` configures Gemini as an **embedding** provider only, not as an LLM. Historically it set up both; that was changed because Gemini embeddings are free and good, while Claude/OpenRouter are better for summarisation.

## Embedding providers

Supported: `Gemini`, `OpenAI`, `OpenRouter`, `Ollama`.

Env-driven config — each provider reads its own block at server start:

```env
GOOGLE_API_KEY=...
GEMINI_EMBEDDING_MODEL=text-embedding-004
GEMINI_EMBEDDING_PRIORITY=10

OPENAI_API_KEY=...
OPENAI_EMBEDDING_MODEL=text-embedding-3-small
OPENAI_EMBEDDING_PRIORITY=20

OLLAMA_URL=http://localhost:11434
OLLAMA_EMBEDDING_MODEL=nomic-embed-text
OLLAMA_EMBEDDING_PRIORITY=30
```

Lower priority number = tried first. If unset, defaults are sensible.

### Inspect at runtime

```bash
curl -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/providers/embedding
```

Returns each configured provider with `available: true/false`, `last_error`, `priority`, `model`, and recent latency.

## LLM providers

Supported: `OpenRouter`, `Anthropic`, `OpenAI`, plus any **OpenAI-compatible endpoint** via custom headers.

```env
OPENROUTER_API_KEY=...
OPENROUTER_MODEL=anthropic/claude-haiku-4.5
OPENROUTER_PRIORITY=10

ANTHROPIC_API_KEY=...
ANTHROPIC_MODEL=claude-haiku-4-5-20251001
ANTHROPIC_PRIORITY=20

OPENAI_API_KEY=...
OPENAI_LLM_MODEL=gpt-4o-mini
OPENAI_LLM_PRIORITY=30
```

### OpenAI-compatible custom endpoint

For Together, Groq, vLLM, etc., use the OpenAI block with overrides:

```env
OPENAI_API_KEY=...
OPENAI_BASE_URL=https://api.together.xyz/v1
OPENAI_LLM_MODEL=meta-llama/Llama-3.3-70B-Instruct-Turbo
OPENAI_EXTRA_HEADERS='{"X-Custom": "value"}'
```

### Give a project its own provider (and payer)

Every project uses the server's LLM providers unless an admin gives it one of its own. Then only that provider serves the project's calls, with no fallback: if it fails, the project's LLM work pauses until it answers.

```bash
# A second account of the same type: a label plus provider_type.
# projects_only keeps it out of the server's own list.
curl -X POST -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "team-a", "provider_type": "anthropic", "api_key": "...", "projects_only": true}' \
  http://localhost:8765/providers/llm

# Give it to a project; null returns the project to the server's providers.
curl -X PUT -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"provider_id": "<provider id>"}' \
  http://localhost:8765/projects/$PROJECT/llm-provider

# Who paid for what, last seven days
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/providers/llm/token-usage
```

Embeddings always use the server's embedding providers.

- **New project:** creating a remote project queues its first index at once, on the server's providers. Create it with `"paused": true`, choose the provider, then resume it with `DELETE /projects/$PROJECT/pause`.
- **Key:** change a `projects_only` provider's key through the API. Startup never writes environment keys to it, even when the names match.

### Name the project on each call (gateways)

A gateway in front of several payers can bill each Fold project to its own account if Fold names the project. Set `"send_project_header": true` in an LLM provider's stored config, and every call Fold makes for a project carries `X-Fold-Project: <project id>`. Calls for no project and health probes carry none. It is off by default, and it is read from the stored config only (not from env). To turn it on, send the provider's full config with the key added:

```bash
curl -X PUT -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"config": {"provider_type": "openai_compat", "endpoint": "...", "model": "...", "send_project_header": true}}' \
  http://localhost:8765/providers/llm/$ID
```

### Opt out of router prompt caching

Routers such as CLIProxyAPI may inject prompt-cache breakpoints on `/v1/chat/completions` calls when no `cache_control` is present. Fold's file-summary prompts rarely repeat, so cache writes add cost without read hits. Set `"disable_prompt_caching": true` in the provider's stored `config` JSON (off by default) to include `"prompt_cache_options": {"mode": "explicit"}` in the request body so the router skips cache-breakpoint injection.

### Per-provider summary output limit

Set `"summary_max_tokens": 2048` (positive integer) in an LLM provider's stored `config` JSON to override the single-item summary output ceiling (default `1500` tokens; multi-section batches scale proportionally from this value). When a summary is cut off at the output limit, Fold recognises the truncation and retries once with double the limit and a brevity instruction instead of splitting the batch.

### Inspect at runtime

```bash
curl -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/providers/llm
```

## Priority and fallback

Within each stack:
1. Sort providers by priority asc.
2. Try the top-priority provider.
3. On failure: log, mark provider degraded, try the next.
4. Failed providers are retried periodically via a circuit-breaker (error threshold + health check interval).

A provider with no API key is **not configured** — it's skipped, not failed.

## Change provider config without restart

Most provider config is env-driven and locked at boot. To change models, keys, or priorities you typically need to:

1. Update `.env`.
2. Restart the server (`srv/stop-server.ps1` then `srv/start-server.ps1`).

Some providers expose runtime endpoints:

```bash
# Mark a provider as disabled at runtime (admin only)
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/providers/embedding/$NAME/disable

# Re-enable
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/providers/embedding/$NAME/enable
```

Useful for forcing fallback during an outage without a restart.

## Cost and rate-limit notes

- **Gemini embeddings** — free up to generous quota, default for most installs.
- **OpenRouter LLM** — pay-as-you-go, but Claude Haiku is cheap for summaries (~$0.25/MTok). Set `OPENROUTER_MODEL` to control cost.
- **Anthropic direct** — same model availability, can be cheaper at scale; needs separate key.
- **Ollama** — local, free, but slow and quality varies. Good for air-gapped installs. For slow local models, raise `LLM_REQUEST_TIMEOUT_SECS` (default 120 s, or set per-provider `config.timeout_secs`); summaries already run one at a time when the only enabled LLM provider is local and `CHUNK_SUMMARY_CONCURRENCY` is unset.

`INDEXING_CONCURRENCY=4` (env) controls how many files index in parallel — also the rate-limit pressure on providers. Lower it if you're hitting rate limits.

## Troubleshooting

| Symptom | Likely cause |
|---|---|
| Indexing stuck, no progress | All embedding providers down — check `/providers/embedding` |
| Memories created with empty summaries | LLM provider failing silently — check `/providers/llm` |
| `dimension mismatch` errors | Provider returning non-768-dim embeddings — wrong model or `dimensions` not honoured. Drop collections and reindex with the right model. |
| Sudden cost spike | Default model changed or `INDEXING_CONCURRENCY` too high |

For deeper failures load `fold-troubleshooting`.
