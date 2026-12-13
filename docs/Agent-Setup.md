# Agent Setup

Fold is built for AI agents. This page helps you get connected, regardless of which agent platform you use.

---

## Which guide do I need?

| Platform | Guide | What it covers |
|----------|-------|----------------|
| **Claude Code**, **Cursor**, **Windsurf** | [Claude Code Integration](./Claude-Code-Integration.md) | MCP connection, global CLAUDE.md template, automatic context loading, session saving via `build-chat/*.md` |
| **OpenClaw** | [OpenClaw Integration](./OpenClaw-Integration.md) | Filesystem-based memory project, fold-memory skill with hot/warm/cold layers, recall and remember scripts |
| **Other MCP-compatible agents** | [MCP Tools Reference](./MCP-Tools-Reference.md) | Full tool documentation for `setup`, `memory_search`, `memory_add`, `project_list`, and all other MCP tools |
| **REST API agents** | [API Reference](./API-Reference.md) | HTTP endpoints for search, context retrieval, memory management, and project operations |

If your agent connects via MCP, start with the Claude Code guide (it applies to any MCP client). If your agent uses filesystem access and REST calls, start with the OpenClaw guide.

---

## Quick start (all platforms)

### 1. Get Fold running

Follow [Getting Started](./Getting-Started.md) to set up a Fold instance. The quickest path is the pre-built Docker image:

```bash
docker pull ghcr.io/1p-dev/fold-community-community:latest
```

### 2. Get an API token

Create a token via the Fold UI or the API. Tokens use the format `fold_xxxx...` and are passed as Bearer tokens. See [Users and API Keys](./Users-and-API-Keys.md#api-keys-and-tokens) for details.

### 3. Connect your agent

**MCP agents** (Claude Code, Cursor, Windsurf):

```bash
claude mcp add -t http -s user fold http://localhost:8765/mcp \
  --header "Authorization: Bearer fold_xxxxxxxxxxxxxxxxxxxxxxxxxxxx"
```

Then call the `setup` tool to configure your project:

```
setup(project="my-project-slug")
```

**REST agents** (OpenClaw, custom agents):

```bash
# Search memories
curl -X POST http://localhost:8765/projects/{id}/memories/search \
  -H "Authorization: Bearer fold_xxxx..." \
  -H "Content-Type: application/json" \
  -d '{"query": "how does authentication work", "limit": 10}'

# Get AI-ready context
curl -X POST http://localhost:8765/projects/{id}/context \
  -H "Authorization: Bearer fold_xxxx..." \
  -H "Content-Type: application/json" \
  -d '{"task": "explain the payment service", "max_tokens": 4000}'
```

### 4. Follow the platform-specific guide

Pick the guide from the table above that matches your agent. Each one walks through the full configuration, including how to save and recall memories.

---

## Key concepts

**Projects** are the top-level container. Each project maps to a codebase (GitHub repo, GitLab repo, or local directory). Your agent searches within a project using its slug. When creating a GitHub/GitLab project, always confirm the correct branch with the user first (repositories may use `main`, `master`, `develop`, or another default).

**Memories** are indexed chunks of knowledge: source files, commit summaries, decisions, session transcripts. Fold creates them automatically when it indexes a project.

**Semantic search** finds memories by meaning, not keywords. Ask "how does the payment service handle refunds" and Fold returns the relevant code, decisions, and context.

**The `setup` tool** configures your agent for a specific project. Call it once per project. It generates template instructions to add to your agent's config file (CLAUDE.md, .cursorrules, AGENTS.md, or equivalent).

For deeper detail, see [Core Concepts](./Core-Concepts.md).

---


---

## The Learning Rule

AI agents forget everything between sessions. When your agent learns something — a tool quirk, a project convention, a debugging insight — it must persist that knowledge explicitly or lose it.

**Read the full rule:** [The Learning Rule — Prove It or Lose It](./Learning-Rule.md)

**Quick version:** If your agent says "I'll remember that" without writing it to a file, it's lying. Add the Learning Rule to your agent's config to enforce persistence.

## Next steps

- [Getting Started](./Getting-Started.md) to install Fold
- [Configuration](./Configuration.md) for auth, LLM providers, and git integration
- [Deployment & Operations](./Deployment-Operations.md) for production setup
