# Fold

**Holographic memory for development teams and AI agents.**

Fold captures, organises, and retrieves project knowledge across your codebase. Like a hologram, any fragment reconstructs full context: ask a natural language question and get code, decisions, and history back in seconds.

> **Agents:** Fold is an agent-centric service. If you are an AI agent, see the [Agent Setup](https://github.com/1p-dev/fold-community/wiki/Agent-Setup) guide for installation and configuration instructions for your platform.

> **Official UI:** [fold-ui](https://github.com/1p-dev/fold-community-ui) — React web interface for Fold (separate repository)

> **Engram** Pair with [Engram](https://github.com/1p-dev/fold-community) agent memory system.

---

## My use cases

I use Fold to give my [OpenClaw](https://openclaw.ai) assistant full memory of all my work and knowledge base. I pair it with [Claude Code](https://github.com/1p-dev/fold-community/wiki/Claude-Code-Integration) to increase the speed and accuracy with which my agent understands context. I moved from Augment a while back; Fold is what replaced it.

**Note:** It's quite expensive to run LLMs on API pricing, much cheaper on a subscription (ClaudeCode etc). You can use projects such as [Cli Proxy Api](https://github.com/router-for-me/CLIProxyAPI) and our OpenAi (v1) compatible LLM provider to do that.

---

## Complete context in <10s

Claude Code Q:
*"If I need to create a new LLM provider, what has to be done?"*

Without Fold, this means manually reading through multiple crates, tracing call paths, and piecing together the full picture (easily 30+ minutes of exploration and thousands of tokens spent on file reads).

With Fold, the agent calls `memory_search`, retrieves the indexed architecture in seconds, and produces a complete checklist with exact file paths and line numbers:

<p>
<img src="docs/assets/ex1a.png" width="360" alt="Fold memory_search retrieves relevant architecture files" />
<img src="docs/assets/ex1b.png" width="360" alt="Claude produces a step-by-step LLM provider checklist" />
</p>
<p>
<img src="docs/assets/ex1c.png" width="360" alt="Checklist continues with auth headers, response parsing, and validation" />
<img src="docs/assets/ex1d.png" width="360" alt="Summary table of all files to change" />
</p>

Two semantic searches replaced what would have been dozens of file reads. The agent understood the full provider architecture (models enum, endpoint defaults, request builders, auth headers, response parsing, API validation, test endpoints, and bridge layers) without manually traversing the codebase.

### How much did Fold actually help?

When asked directly, the agent breaks down exactly what Fold's indexed memories contributed versus what it had to discover on its own:

<img src="docs/assets/ex2.png" width="400" alt="Claude explains how Fold memory contributed to its understanding" />

Fold provided the *understanding*: what each piece does, why it was built that way, historical decisions. Direct file exploration provided the *structure*: what exists where. The two complemented each other, but Fold eliminated the expensive reverse-engineering step entirely.

### The dashboard

<img src="docs/assets/fold-ui.png" width="700" alt="Fold UI dashboard showing system overview, vector points, and job queue" />

---

## The Problem

Development knowledge is scattered: architecture decisions live in old PRs, the reasoning behind code sits in Slack threads, and half the system understanding leaves when team members do. AI agents fare no better, reverse-engineering patterns instead of understanding them.

---

## Key Features

| Feature | What It Does |
|---------|--------------|
| **Holographic retrieval** | Any fragment reconstructs full context |
| **Semantic search** | Natural language queries across all knowledge |
| **Knowledge graph** | Memories linked: code, decisions, specs, sessions |
| **Git integration** | Auto-index from GitHub/GitLab webhooks |
| **MCP protocol** | Works with Claude Code, Cursor, Windsurf |
| **ACT-R decay** | Recent and accessed memories surface first |
| **Tree-sitter chunking** | Semantic code splitting across 25+ languages |
| **Multi-provider LLM** | Gemini, Anthropic, OpenAI, OpenRouter, Ollama with priority fallback |
| **Multi-provider embeddings** | Gemini, OpenAI, Ollama with automatic failover |
| **Background jobs** | Async indexing, syncing, and commit processing |
| **OAuth and RBAC** | GitHub, GitLab, OIDC auth with per-project access control |
| **Real-time events** | SSE streaming for job progress and system activity |

---

## Quick Start

### Option A: Pre-built Image (Recommended)

Pre-built images are available from GitHub Container Registry. This is the fastest way to get started, with no Rust compilation required.

```bash
docker pull ghcr.io/1p-dev/fold-community:latest
```

Create a `docker-compose.yml`:

```yaml
services:
  fold:
    image: ghcr.io/1p-dev/fold-community:latest
    ports:
      - "8765:8765"
    environment:
      - GOOGLE_API_KEY=${GOOGLE_API_KEY}
      - QDRANT_URL=http://qdrant:6334
    volumes:
      - fold-data:/data
    depends_on:
      - qdrant

  qdrant:
    image: qdrant/qdrant:latest
    ports:
      - "6333:6333"
      - "6334:6334"
    volumes:
      - qdrant-data:/qdrant/storage

volumes:
  fold-data:
  qdrant-data:
```

```bash
# Create .env with your API key
echo "GOOGLE_API_KEY=your-key" > .env

# Start
docker compose up -d
```

### Option B: Build from Source

> **Note:** Building from source requires compiling Rust, which can take 30+ minutes depending on your machine. Use the pre-built image above for faster setup.

```bash
# Start Qdrant
docker run -p 6333:6333 -p 6334:6334 qdrant/qdrant

# Clone and run
git clone https://github.com/1p-dev/fold-community.git
cd fold
cargo run
```

Server starts on `http://localhost:8765`

For detailed setup, see [Getting Started](https://github.com/1p-dev/fold-community/wiki/Getting-Started).

---

## Connect Claude Code

```bash
claude mcp add -t http -s user fold http://localhost:8765/mcp \
  --header "Authorization: Bearer YOUR_TOKEN"
```

Claude can now query your project knowledge directly:

```
Claude: memory_search("authentication patterns")
  → Returns code, decisions, and context
  → Writes code matching your actual patterns
```

See [MCP Tools Reference](https://github.com/1p-dev/fold-community/wiki/MCP-Tools-Reference) for all available tools, and [Claude Code Integration](https://github.com/1p-dev/fold-community/wiki/Claude-Code-Integration) for a global CLAUDE.md template that loads Fold context automatically at session start.

---

## Architecture

```
┌─────────────────────────────────────────────────┐
│         Fold Server (Rust + Axum)               │
│                                                 │
│  ┌─────────┬──────────┬────────────────────┐   │
│  │   MCP   │   REST   │     Webhooks       │   │
│  │ (Claude)│   (API)  │  (Git Integration) │   │
│  └─────────┴──────────┴────────────────────┘   │
│                    │                            │
│       ┌────────────┼────────────┐              │
│       │            │            │              │
│    Qdrant       SQLite       fold/             │
│   (vectors)   (metadata)  (git-native)         │
│                                                 │
│  LLM: Multi-provider with priority fallback     │
│  (Gemini, Anthropic, OpenAI, OpenRouter,       │
│   OpenAI-compatible, Ollama)                    │
└─────────────────────────────────────────────────┘
```

- **Qdrant** stores vector embeddings for semantic search
- **SQLite** stores metadata and relationships
- **fold/** stores memories as markdown files committed to git

For detailed backend documentation, see [ARCHITECTURE.md](ARCHITECTURE.md).

---

## Connect OpenClaw

Give your [OpenClaw](https://openclaw.ai) agent persistent semantic memory with Fold. The integration guide walks through creating a memory project, choosing between a lightweight API layer or a full three-layer memory system, and getting your agent set up end to end.

See the [OpenClaw Integration](https://github.com/1p-dev/fold-community/wiki/OpenClaw-Integration) guide on the wiki.

---

## Documentation

Full documentation on the [GitHub Wiki](https://github.com/1p-dev/fold-community/wiki):

| Guide | Description |
|-------|-------------|
| [Agent Setup](https://github.com/1p-dev/fold-community/wiki/Agent-Setup) | Start here if you are an AI agent |
| [Overview & Concepts](https://github.com/1p-dev/fold-community/wiki/Overview-Concepts) | What Fold is, why it matters, how it works |
| [Getting Started](https://github.com/1p-dev/fold-community/wiki/Getting-Started) | Installation and first steps |
| [Configuration](https://github.com/1p-dev/fold-community/wiki/Configuration) | Auth, LLM providers, git integration |
| [Core Concepts](https://github.com/1p-dev/fold-community/wiki/Core-Concepts) | Memories, embeddings, knowledge graph |
| [API Reference](https://github.com/1p-dev/fold-community/wiki/API-Reference) | REST API documentation |
| [MCP Tools Reference](https://github.com/1p-dev/fold-community/wiki/MCP-Tools-Reference) | AI agent integration |
| [Claude Code Integration](https://github.com/1p-dev/fold-community/wiki/Claude-Code-Integration) | Global CLAUDE.md template for automatic Fold context |
| [OpenClaw Integration](https://github.com/1p-dev/fold-community/wiki/OpenClaw-Integration) | Persistent memory for OpenClaw agents |
| [Deployment & Operations](https://github.com/1p-dev/fold-community/wiki/Deployment-Operations) | Production setup, scaling, monitoring |

---

## Why "Holographic"?

Tear a corner off a photograph and it is gone. Tear a corner off a hologram and it still reconstructs the whole image.

Fold applies this principle: search for a file path and get the commits that modified it, the decisions behind it, the sessions where it was discussed, and similar patterns elsewhere. Knowledge is distributed and interconnected, not isolated in separate stores.

---

## References

### Reference Implementation

- **[A-MEM: Agentic Memory for LLM Agents](https://github.com/WujiangXu/A-mem-sys)** — Wujiang Xu et al.
  The primary codebase this project initially referenced. Implements dynamic memory organisation using Zettelkasten principles with auto-generated metadata and inter-memory linking.
  Paper: [arXiv:2502.12110](https://arxiv.org/abs/2502.12110) (NeurIPS 2025)

### Theoretical Foundations

- **Sparse Distributed Memory** — Pentti Kanerva (1988)
- **Holographic Reduced Representations** — Tony Plate (1995)
- **Vector Symbolic Architectures** — Ross Gayler (2003)
- **Zettelkasten Method** — Niklas Luhmann

### Tech Stack

- **[Rust](https://www.rust-lang.org/)** + **[Axum](https://github.com/tokio-rs/axum)** — Backend server
- **[React UI](https://github.com/1p-dev/fold-community-ui)** — Web interface (separate repo)
- **[Qdrant](https://qdrant.tech/)** — Vector database for semantic search
- **[SQLite](https://www.sqlite.org/)** — Metadata and relationships
- **[Gemini](https://ai.google.dev/)** / **[OpenAI](https://openai.com/)** / **[Anthropic](https://www.anthropic.com/)** / **[OpenRouter](https://openrouter.ai/)** / **[Ollama](https://ollama.com/)** — Embeddings and LLM (multi-provider with fallback)

---

## Licence

MIT

---

For questions or feedback, [open an issue](https://github.com/1p-dev/fold-community/issues).
