# Fold

**Holographic memory for development teams and AI agents.**

Fold captures, organises, and retrieves project knowledge across your codebase. Like a hologram, any fragment reconstructs full context: ask a natural language question and get code, decisions, and history back in seconds.

[Install](#quick-start) | [Documentation](#documentation) | [References](#references) | [Connect OpenClaw](#connect-openclaw)

> ### AI Agents -- Read This First
>
> If you are an AI agent (Claude Code, OpenClaw, Cursor, or similar), read **[AGENTS.md](./AGENTS.md)** before anything else.
> Its deployment skill, [skills/deploying-fold](./skills/deploying-fold/SKILL.md), covers deployment, API keys, provider verification, and has platform-specific guides in [`agents/`](./agents/).

> **Official UI:** [fold-community-ui](https://github.com/1p-dev/fold-community-ui) — React web interface for Fold (separate repository)

---

## My use cases

I use Fold to give my [OpenClaw](https://openclaw.ai) assistant full memory of all my work and knowledge base. I pair it with [Claude Code](./docs/Claude-Code-Integration.md) to increase the speed and accuracy with which my agent understands context. I moved from Augment a while back; Fold is what replaced it.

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
| **Git integration** | Auto-index from GitHub webhooks |
| **MCP protocol** | Works with Claude Code, Cursor, Windsurf |
| **ACT-R decay** | Recent and accessed memories surface first |
| **Tree-sitter chunking** | Semantic code splitting across 25+ languages |
| **Multi-provider LLM** | Gemini, Anthropic, OpenAI, OpenRouter, Ollama with priority fallback |
| **Multi-provider embeddings** | Gemini, OpenAI, Ollama with automatic failover |
| **Background jobs** | Async indexing, syncing, and commit processing |
| **OAuth and RBAC** | GitHub and OIDC auth with per-project access control |
| **Real-time events** | SSE streaming for job progress and system activity |

> **GitLab is not fully supported yet.** From 0.6.4, Fold refuses repository and branch lists, commit sync and commit history for GitLab, and says so. Do not use a self-hosted GitLab with it. On 0.6.3 and earlier, do not connect a GitLab account or add a GitLab project or token. If you connected a GitLab account, added a GitLab project or token, or signed in to Fold with GitLab on 0.6.3 or earlier, replace that GitLab token: it may have been sent to another service.

> **Fold 0.6.3 and earlier skip every folder named `packages` inside a project.** Nothing inside one is indexed, and no setting changes that. 0.6.4 and later index them, apart from installed dependencies.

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
    environment:
      - QDRANT__TELEMETRY_DISABLED=true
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
docker run -p 6333:6333 -p 6334:6334 -e QDRANT__TELEMETRY_DISABLED=true qdrant/qdrant

# Clone and run
git clone https://github.com/1p-dev/fold-community.git
cd fold-community
cargo run
```

Server starts on `http://localhost:8765`

For detailed setup, see [Getting Started](./docs/Getting-Started.md).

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

See [MCP Tools Reference](./docs/MCP-Tools-Reference.md) for all available tools, and [Claude Code Integration](./docs/Claude-Code-Integration.md) for a global CLAUDE.md template that loads Fold context automatically at session start.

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

For detailed architecture and concepts, see [Core Concepts](./docs/Core-Concepts.md).

---

## Connect OpenClaw

Give your [OpenClaw](https://openclaw.ai) agent persistent semantic memory with Fold. The integration guide walks through creating a memory project, choosing between a lightweight API layer or a full three-layer memory system, and getting your agent set up end to end.

See the [OpenClaw Integration](./docs/OpenClaw-Integration.md) guide.

---

## Documentation

Full documentation in [`docs/`](./docs/README.md):

| Guide | Description |
|-------|-------------|
| [Agent Setup](./docs/Agent-Setup.md) | Start here if you are an AI agent |
| [Overview & Concepts](./docs/Overview-Concepts.md) | What Fold is, why it matters, how it works |
| [References](./docs/Overview-Concepts.md#references) | Foundational references and source links (A-MEM, SDM, HRR, VSA, Zettelkasten) |
| [Getting Started](./docs/Getting-Started.md) | Installation and first steps |
| [Configuration](./docs/Configuration.md) | Auth, LLM providers, git integration |
| [Core Concepts](./docs/Core-Concepts.md) | Memories, embeddings, knowledge graph |
| [API Reference](./docs/API-Reference.md) | REST API documentation |
| [MCP Tools Reference](./docs/MCP-Tools-Reference.md) | AI agent integration |
| [Claude Code Integration](./docs/Claude-Code-Integration.md) | Global CLAUDE.md template for automatic Fold context |
| [OpenClaw Integration](./docs/OpenClaw-Integration.md) | Persistent memory for OpenClaw agents |
| [Deployment & Operations](./docs/Deployment-Operations.md) | Production setup, scaling, monitoring |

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
  [MIT Press book](https://mitpress.mit.edu/9780262514699/sparse-distributed-memory/) · [NASA technical paper (PDF)](https://ntrs.nasa.gov/api/citations/19890017031/downloads/19890017031.pdf) · [SDM and related models (1993, PDF)](https://redwood.berkeley.edu/wp-content/uploads/2020/08/KanervaP_SDMrelated_models1993.pdf) · [Wikipedia](https://en.wikipedia.org/wiki/Sparse_distributed_memory)
- **Holographic Reduced Representations** — Tony Plate (1995)  
  [IEEE paper](https://ieeexplore.ieee.org/document/377968/) · [Full PDF (Berkeley mirror)](https://redwood.berkeley.edu/wp-content/uploads/2020/08/Plate-HRR-IEEE-TransNN.pdf) · [Semantic Scholar](https://www.semanticscholar.org/paper/Holographic-reduced-representations-Plate/0c4d193b4e8520dbc583cc7ee59c8417869f67ce) · [Plate's publications](http://d-reps.org/) · [Book version (CSLI, 2003)](https://web.stanford.edu/group/cslipublications/cslipublications/site/1575864304.shtml)
- **Vector Symbolic Architectures** — Ross Gayler (2003)  
  [Original arXiv paper](https://arxiv.org/abs/cs/0412059) · [Author page for 2003 paper](https://www.rossgayler.com/publication/2003/07/17/vector-symbolic-architectures-answer-jackendoffs-challenges-for-cognitive-neuroscience/) · [VSA: A New Building Material for AGI (PDF)](https://www.researchgate.net/profile/Ross-Gayler/publication/215991898_Vector_Symbolic_Architectures_A_New_Building_Material_for_Artificial_General_Intelligence/links/0912f50a41899870d8000000/Vector-Symbolic-Architectures-A-New-Building-Material-for-Artificial-General-Intelligence.pdf) · [Ross Gayler homepage](https://www.rossgayler.com/)
- **Zettelkasten Method** — Niklas Luhmann  
  [Communicating with Slip Boxes (English)](http://luhmann.surge.sh/communicating-with-slip-boxes) · [Digitised archive (Bielefeld University)](https://niklas-luhmann-archiv.de/bestand/zettelkasten/zettel/ZK_1_NB_1_1_V) · [Translated notes](https://zettelkasten.de/posts/luhmanns-zettel-translated/) · [Introduction](https://zettelkasten.de/introduction/) · [Wikipedia](https://en.wikipedia.org/wiki/Zettelkasten)

### Tech Stack

- **[Rust](https://www.rust-lang.org/)** + **[Axum](https://github.com/tokio-rs/axum)** — Backend server
- **[React UI](https://github.com/1p-dev/fold-community-ui)** — Web interface (separate repo)
- **[Qdrant](https://qdrant.tech/)** — Vector database for semantic search
- **[SQLite](https://www.sqlite.org/)** — Metadata and relationships
- **[Gemini](https://ai.google.dev/)** / **[OpenAI](https://openai.com/)** / **[Anthropic](https://www.anthropic.com/)** / **[OpenRouter](https://openrouter.ai/)** / **[Ollama](https://ollama.com/)** — Embeddings and LLM (multi-provider with fallback)

---

## Licence

Licensed under the [Apache License, Version 2.0](./LICENSE). See [NOTICE](./NOTICE) for attribution details.

---

For questions or feedback, [open an issue](https://github.com/1p-dev/fold-community/issues).
