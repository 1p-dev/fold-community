# Fold: Holographic Memory for Development Teams

**A semantic memory layer for teams and AI agents.**

Fold is a **holographic memory system** that captures, organizes, and retrieves project knowledge across your entire codebase and team. Think of it as a long-term memory for development — storing decisions, sessions, code patterns, and team context so you (and AI agents like Claude) can always find the right information at the right time.

Built on the principles of **holographic memory** from neuroscience and distributed memory research, Fold lets you reconstruct full context from fragments. Ask a natural language question and get relevant code, decisions, past solutions, and team insights back instantly.

---

## What Problem Does Fold Solve?

### The Knowledge Problem in Development

Modern development teams face a critical problem: **distributed knowledge**.

```
┌─────────────────────────────────────────────────────────────┐
│                    WHERE IS THE KNOWLEDGE?                   │
├─────────────────────────────────────────────────────────────┤
│                                                              │
│  Architecture decisions → Scattered in old PRs, Slack, docs │
│  Why we chose Redis → Vague memory of a meeting 6 mo ago   │
│  How auth works → Spread across 3 different files          │
│  Session from when we fixed the bug → Lost in Git history  │
│  Why this component is structured this way → ???            │
│                                                              │
│  Result: Junior dev takes a week to understand the system  │
│          AI agents make bad decisions without context      │
│          Team knowledge evaporates when people leave       │
│          Same problems get solved multiple times           │
│                                                              │
└─────────────────────────────────────────────────────────────┘
```

Fold solves this by **making all knowledge searchable, connectable, and actionable**.

---

## Why "Holographic"?

### The Hologram Metaphor

In a traditional photograph, if you tear off a corner, that corner is simply gone. But a hologram is fundamentally different:

**Tear off a piece of a hologram, and you can still see the whole image—just fuzzier.**

The entire picture is encoded in every fragment.

```
Traditional Knowledge Store:
  Search for "auth"
  → Find files with "auth" in the name
  → Miss the decision made 6 months ago
  → Miss related session notes
  → Get code without context

Holographic Knowledge (Fold):
  Ask "how do we validate users?"
  → Find code patterns AND related decisions
  → Find sessions where it was discussed
  → Find architectural reasoning
  → Find similar authentication patterns elsewhere
  → Get the complete story, not just files
```

### The Holographic Property in Practice

With Fold, any fragment can reconstruct the whole context:

```
├─ You have a file path: "src/auth.rs"
│  ↓ Fold finds:
│    - All commits that modified this file
│    - Decision: "Use JWT instead of sessions"
│    - Spec: "Authentication Requirements"
│    - Session: "When we migrated from sessions to JWT"
│    - Related files: middleware, login component, tests
│    - Team member who wrote it and when
│
├─ You have a task: "Implement password reset"
│  ↓ Fold finds:
│    - Similar password-related code
│    - Email sending patterns used elsewhere
│    - Security decisions about password storage
│    - Related sessions and specs
│    - Existing password reset implementations
│
└─ You have a question: "How do we handle timeouts?"
   ↓ Fold finds:
     - Timeout handling code patterns
     - Decision: "Exponential backoff for 503 errors"
     - Session: "We had cascading failures until we added backoff"
     - Related timeout patterns in other services
```

---

## AI Benefits: Why Fold Changes Everything for AI Agents

This is where Fold becomes genuinely transformative. Modern AI agents (Claude, Cursor, Windsurf) are powerful, but **they're only as good as the context they can access**.

### The Problem: AI Without Context

```
Without Fold:
┌────────────────────────────────────────────────────────┐
│ User: "Implement a user export feature"                │
│                                                         │
│ AI (Claude):                                           │
│  ✗ Reads raw source code files                         │
│  ✗ Doesn't understand why components are structured   │
│  ✗ Misses architectural decisions                      │
│  ✗ Doesn't know your coding conventions               │
│  ✗ Generates code that doesn't match patterns          │
│  ✗ Needs multiple iterations to get it right          │
│                                                         │
│ Result: 5-10 back-and-forths to get acceptable code   │
└────────────────────────────────────────────────────────┘
```

### The Solution: AI With Fold

```
With Fold:
┌────────────────────────────────────────────────────────┐
│ User: "Implement a user export feature"                │
│                                                         │
│ Claude with Fold (via MCP):                            │
│  ✓ Searches Fold: "Show me export patterns"           │
│  ✓ Gets: existing export code + how it works          │
│  ✓ Gets: architectural decisions about data access    │
│  ✓ Gets: session notes on when export was discussed   │
│  ✓ Gets: security decisions about what data to export │
│  ✓ Gets: related code patterns (auth, filtering)      │
│  ✓ Understands your architecture instantly             │
│  ✓ Writes code matching your patterns first try        │
│                                                         │
│ Result: Quality code immediately, fewer iterations    │
└────────────────────────────────────────────────────────┘
```

### What Fold Gives AI Agents

When Claude or another AI assistant is connected to Fold via MCP (Model Context Protocol), it gains:

#### 1. **Architectural Understanding**

Instead of reverse-engineering your system from raw code, Claude instantly understands:

```
"Why is authentication split across 3 files?"
  → Finds the decision document
  → Understands the reasoning
  → Can explain it to you AND use it to guide implementation
```

#### 2. **Pattern Recognition**

Claude finds similar problems already solved:

```
"Implement pagination for the user list"
  → Fold returns 5 other paginated endpoints
  → Claude sees the exact pattern used
  → Implements consistency, not guessing
```

#### 3. **Decision Compliance**

Claude respects your team's technical decisions:

```
"Add a cache for frequently accessed data"
  → Finds decision: "Use Redis for hot data, SQLite for cold"
  → Finds session: "Why we chose Redis over Memcached"
  → Implements using your exact standards
```

#### 4. **Security & Compliance Awareness**

Claude understands your security posture:

```
"Add an admin feature to delete users"
  → Finds decision: "Only superusers can perform destructive ops"
  → Finds spec: "Log all admin actions"
  → Finds session: "Why we made this policy"
  → Implements with proper checks and logging built-in
```

#### 5. **Relationship Context**

Claude understands how components relate:

```
"Update the payment service API"
  → Finds:
    - Frontend code that calls this API
    - Mobile app that calls this API
    - Middleware patterns used
    - Related auth and validation
    - Error handling patterns
  → Implementation accounts for all consumers
```

#### 6. **Team Context Preservation**

When Claude works on your project, it carries forward your team's knowledge:

```
"We have 5 different microservices"
  → Claude knows the decision to split them that way
  → Understands the architecture
  → Can implement features that integrate properly
  → Knows who to ask for clarification (team status)
  → New team members can understand the rationale
```

### Real-World AI Benefits

#### Scenario 1: Complex Cross-Service Feature

```
Task: "Add real-time notifications across auth, api-gateway, and frontend"

Without Fold:
  Claude reads all three services' code
  → Misses how they were designed to communicate
  → Misses the async/event decision from 6 months ago
  → Implements something that works but violates architecture
  → You have to review and ask for changes
  (2-3 iterations, 2+ hours)

With Fold:
  Claude searches Fold: "How do services communicate?"
  → Finds decision: "Use pub/sub for cross-service events"
  → Finds: Event patterns used in other features
  → Finds: Async handling code and considerations
  → Implements correctly on first try
  (1 iteration, 20 minutes)
```

#### Scenario 2: Onboarding New AI Agent

```
New team member starts using Claude Code on Day 1

Without Fold:
  Claude has no knowledge of your project
  → Takes 3-5 features to learn your patterns
  → Early implementations don't match style
  → Needs to build context gradually
  (First week: slower, more back-and-forth)

With Fold:
  Claude queries Fold: "What are our patterns and conventions?"
  → Gets: All architectural decisions
  → Gets: Code examples from every component
  → Gets: Team notes on how things were solved
  → Immediately understands your project
  (First feature: quality is equivalent to an experienced developer)
```

#### Scenario 3: Fast Iteration During Development

```
Feature: Implement a complex user dashboard with filters, sorting, pagination

Without Fold:
  Claude: "Implement user dashboard"
  You: "Can you add filtering?"
  Claude implements filtering
  You: "Use the same pagination as other lists"
  Claude implements pagination
  You: "Add the same sorting we use everywhere else"
  Claude implements sorting
  (4 iterations, each one pointing out a pattern)

With Fold:
  Claude: "Implement user dashboard"
  → Searches Fold for: filters, pagination, sorting patterns
  → Finds existing implementations
  → Builds dashboard matching all patterns
  → First iteration is complete and consistent
```

---

## How Fold Works: Data Flow

```
┌─────────────────────────────────────────────────────────┐
│        Your Codebase + Team Activity + Git History       │
└────────────────────┬────────────────────────────────────┘
                     │
                     ▼
          ┌──────────────────────┐
          │ Git Webhooks capture │
          │ commits, PRs, changes│
          └──────────┬───────────┘
                     │
                     ▼
          ┌──────────────────────┐
          │  Semantic Indexing   │
          │  (LLM-powered)       │
          └──────────┬───────────┘
                     │
       ┌─────────────┴──────────────┐
       │                            │
       ▼                            ▼
  ┌─────────────┐         ┌──────────────────┐
  │  Qdrant     │         │     SQLite       │
  │  Vectors    │         │     Metadata     │
  │ (semantic)  │         │ (links, graph)   │
  └──────┬──────┘         └────────┬─────────┘
         │                        │
         └────────────┬───────────┘
                      │
                      ▼
          ┌─────────────────────────┐
          │   Knowledge Graph       │
          │  (memories + links)     │
          └────────────┬────────────┘
                       │
         ┌─────────────┼────────────┐
         │             │            │
         ▼             ▼            ▼
    ┌────────┐   ┌─────────┐   ┌──────────┐
    │  REST  │   │   MCP   │   │   Web UI │
    │  API   │   │ (Claude)│   │ (Browser)│
    └────────┘   └─────────┘   └──────────┘
```

---

## Key Features

### For Your Team

| Feature | What It Does |
|---------|-------------|
| **Holographic Retrieval** | Any fragment of knowledge reconstructs full context |
| **Semantic Search** | "Find authentication patterns" → get code, decisions, and sessions at once |
| **Knowledge Graph** | Memories are linked: commits → files → decisions → specs → sessions |
| **Team Awareness** | See who changed what, when decisions were made, what people are working on |
| **Session Tracking** | Store coding notes; automatically linked to related code and decisions |
| **Git Integration** | Auto-index GitHub/GitLab repos; webhooks keep memories in sync |
| **Multi-Project Support** | Isolated memory spaces per project with cross-project linking |
| **Zero Friction** | Works with your existing git repos; no rewriting how you work |

### For AI Agents

| Feature | What It Enables |
|---------|-----------------|
| **MCP Protocol Support** | Works with Claude Code, Cursor, Windsurf, and other MCP clients |
| **Context-Aware Generation** | AI understands your architecture, patterns, and decisions |
| **Relationship Traversal** | AI can find related code, decisions, and specifications automatically |
| **Pattern Matching** | AI finds similar implementations and applies consistent patterns |
| **Decision Compliance** | AI respects architectural decisions without being explicitly told |
| **Local Embeddings** | No API calls to embed documents—embeddings run locally by default |
| **Fallback LLM Chain** | Automatic fallback between Gemini (free), OpenRouter, and OpenAI |

---

## Architecture at a Glance

### System Overview

```
                  ┌──────────────────────────┐
                  │    Your Git Repos        │
                  │  (GitHub/GitLab)         │
                  └───────────┬──────────────┘
                              │
                  Git Webhooks│
                              ▼
    ┌──────────────────────────────────────────────────┐
    │           Fold Server (Rust + Axum)              │
    │                                                  │
    │  ┌─────────┬──────────┬────────────────────┐    │
    │  │   MCP   │  REST    │    Webhooks        │    │
    │  │ (Claude)│  (API)   │  (Git Integration) │    │
    │  └─────────┴──────────┴────────────────────┘    │
    │                  │                               │
    │  ┌──────────────▼──────────────┐                │
    │  │    Services Layer           │                │
    │  │  (Search, Index, Graph)     │                │
    │  └──────────────┬──────────────┘                │
    │           │             │                       │
    │    ┌──────▼───┐   ┌─────▼──────┐               │
    │    │  Qdrant  │   │  SQLite    │               │
    │    │ Vectors  │   │  Metadata  │               │
    │    └──────────┘   └────────────┘               │
    │                                                  │
    │  LLM: Gemini (free) → OpenRouter → OpenAI      │
    └──────────────────────────────────────────────────┘
         │                    │                  │
         ▼                    ▼                  ▼
    ┌──────────┐         ┌──────────┐      ┌───────────┐
    │  Claude  │         │ Team Web │      │ CI Tools  │
    │  Code    │         │    UI    │      │  & Scripts│
    └──────────┘         └──────────┘      └───────────┘
```

### What Happens When You Search

```
┌─────────────────────────────────────────────────────────┐
│  User Query: "Show me auth patterns in our codebase"    │
└────────────────┬────────────────────────────────────────┘
                 │
                 ▼
    ┌────────────────────────────┐
    │ Convert query to semantic  │
    │ embedding using LLM        │
    └────────────┬───────────────┘
                 │
                 ▼
    ┌────────────────────────────┐
    │ Search Qdrant vector store │
    │ for similar embeddings     │
    └────────────┬───────────────┘
                 │
     ┌───────────┼──────────────┬─────────────┐
     │           │              │             │
     ▼           ▼              ▼             ▼
  ┌─────┐   ┌────────┐   ┌──────────┐  ┌──────────┐
  │ JWT │   │ OAuth  │   │ Session  │  │ Decision │
  │Code │   │ Code   │   │  Notes   │  │Document  │
  └──┬──┘   └───┬────┘   └────┬─────┘  └────┬─────┘
     │          │             │             │
     │          │   ┌─────────┼─────────┐   │
     │          │   │ Knowledge Graph  │   │
     │          │   │ (links between   │   │
     │          │   │  all these)      │   │
     │          │   └────────┬─────────┘   │
     │          │            │             │
     └──────────┼────────────┼─────────────┘
                │            │
                ▼            ▼
        ┌──────────────────────────────────┐
        │ Combine with graph relationships │
        │ Auth code + Sessions + Decisions │
        │ + Why JWT was chosen + Team info │
        └──────────┬───────────────────────┘
                   │
                   ▼
    ┌──────────────────────────────────────┐
    │ Return rich context to user/Claude   │
    │                                      │
    │ Here's what we learned about auth:  │
    │ - Session from 2 months ago          │
    │ - Related code files and patterns    │
    │ - Architectural decisions            │
    │ - Team member who built it           │
    │ - Related security requirements      │
    └──────────────────────────────────────┘
```

---

## Memory Model

Fold uses a **unified memory model** where all knowledge is stored as memories with flexible types and sources.

```
Memory = Content + Metadata + Relationships

Every memory has:
- Type: codebase, session, spec, decision, commit, pr, task, general
- Source: File (auto-indexed), Agent (manual/AI), or Git (from webhooks)
- Content: Storage depends on source:
    - Agent memories: stored in fold/ directory as markdown
    - File/Git memories: LLM summaries stored in SQLite
- Metadata: Keywords, tags, context
- Embeddings: Vector representation for semantic search
- Links: Relationships to other memories

Examples:
- Codebase memory (source: File): Auto-indexed source code (summary in SQLite)
- Session memory (source: Agent): "We fixed the authentication bug" (in fold/)
- Decision memory (source: Agent): "We chose Redis for caching" (in fold/)
- Spec memory (source: Agent): Feature requirements (in fold/)
- Commit memory (source: Git): AI-summarised commit from webhook (in SQLite)

All memories are:
✓ Semantically searchable
✓ Linked in knowledge graph
✓ Accessible via API, MCP, and web UI

The fold/ directory contains only human and AI-authored content.
```

---

## Fold vs. Traditional Approaches

### The Traditional Problem

```
Traditional Code Search:
  You: "How do we validate emails?"

  Search Results:
  ❌ email_validator.js (just code, no context)
  ❌ test_email.ts (tests, not the why)
  ❌ "email" appears in 200+ files

  Reality:
  → You read code hoping one is right
  → You might miss the security decision made 6 months ago
  → New team members take days to understand it
  → AI agents reverse-engineer patterns instead of understanding them
```

### The Fold Advantage

```
Fold Search:
  You: "How do we validate emails?"

  Fold Returns:
  ✓ Validation code (the WHAT)
  ✓ Decision: "Use third-party validator for PCI compliance"
  ✓ Session: "When we added 2FA, why validation matters"
  ✓ Spec: "Email validation requirements from security audit"
  ✓ Related files: auth system, payment system
  ✓ Team member who implemented it

  Result:
  → Complete understanding in seconds
  → Patterns visible across the codebase
  → AI agents write better code on first try
```

---

## The Holographic Memory Foundation

Fold is built on neuroscience and mathematical research into how memory works:

### Why Holographic?

Research shows that biological memory doesn't store information in isolated locations. Instead, memory is **distributed** — the entire memory is spread across many neurons, with the property that damaging part of the system doesn't completely erase memories.

Similarly, Fold distributes knowledge:

```
┌─────────────────────────────────────┐
│     Biological Memory               │
├─────────────────────────────────────┤
│ Memories are distributed            │
│ Fragments can reconstruct the whole │
│ Damage to part = fuzzier, not lost  │
│ Similarity enables retrieval        │
└─────────────────────────────────────┘
                  ↓
         Applied in Fold:
┌─────────────────────────────────────┐
│ Knowledge is linked and indexed      │
│ Fragment ("src/auth.rs") reconstructs:
│  - Related commits                  │
│  - Decisions about auth             │
│  - Sessions where it was discussed  │
│  - Similar patterns elsewhere       │
│ Damaged/missing data = fuzzier      │
│  search (still works)               │
│ Similarity enables semantic search  │
└─────────────────────────────────────┘
```

### References

Fold is grounded in decades of memory research and implementation work:

- **A-MEM: Agentic Memory for LLM Agents** (Xu et al., NeurIPS 2025) — Dynamic memory organisation with metadata generation and inter-memory linking using Zettelkasten ideas. [Codebase](https://github.com/WujiangXu/A-mem-sys) · [Paper (arXiv:2502.12110)](https://arxiv.org/abs/2502.12110)
- **Sparse Distributed Memory** (Kanerva, 1988) — Content-addressable retrieval by similarity. [MIT Press book](https://mitpress.mit.edu/9780262514699/sparse-distributed-memory/) · [NASA technical paper (PDF)](https://ntrs.nasa.gov/api/citations/19890017031/downloads/19890017031.pdf) · [SDM and related models (1993, PDF)](https://redwood.berkeley.edu/wp-content/uploads/2020/08/KanervaP_SDMrelated_models1993.pdf) · [Wikipedia](https://en.wikipedia.org/wiki/Sparse_distributed_memory)
- **Holographic Reduced Representations** (Plate, 1995) — Distributed compositional representations. [IEEE paper](https://ieeexplore.ieee.org/document/377968/) · [Full PDF (Berkeley mirror)](https://redwood.berkeley.edu/wp-content/uploads/2020/08/Plate-HRR-IEEE-TransNN.pdf) · [Semantic Scholar](https://www.semanticscholar.org/paper/Holographic-reduced-representations-Plate/0c4d193b4e8520dbc583cc7ee59c8417869f67ce) · [Plate's publications](http://d-reps.org/) · [Book version (CSLI, 2003)](https://web.stanford.edu/group/cslipublications/cslipublications/site/1575864304.shtml)
- **Vector Symbolic Architectures** (Gayler, 2003) — Operations on distributed meaning. [Original arXiv paper](https://arxiv.org/abs/cs/0412059) · [Author page for 2003 paper](https://www.rossgayler.com/publication/2003/07/17/vector-symbolic-architectures-answer-jackendoffs-challenges-for-cognitive-neuroscience/) · [VSA: A New Building Material for AGI (PDF)](https://www.researchgate.net/profile/Ross-Gayler/publication/215991898_Vector_Symbolic_Architectures_A_New_Building_Material_for_Artificial_General_Intelligence/links/0912f50a41899870d8000000/Vector-Symbolic-Architectures-A-New-Building-Material-for-Artificial-General-Intelligence.pdf) · [Ross Gayler homepage](https://www.rossgayler.com/)
- **Zettelkasten Method** (Luhmann) — Interconnected note-taking with explicit links. [Communicating with Slip Boxes (English)](http://luhmann.surge.sh/communicating-with-slip-boxes) · [Digitised archive (Bielefeld University)](https://niklas-luhmann-archiv.de/bestand/zettelkasten/zettel/ZK_1_NB_1_1_V) · [Translated notes](https://zettelkasten.de/posts/luhmanns-zettel-translated/) · [Introduction](https://zettelkasten.de/introduction/) · [Wikipedia](https://en.wikipedia.org/wiki/Zettelkasten)

---

## What Fold Is NOT

To set expectations:

| What Fold Is NOT | Why |
|---|---|
| A code repository | We don't replace Git; we index it |
| A chat history store | We're not a conversation log; we're semantic memory |
| A documentation tool | Though it CAN integrate documentation |
| A task manager | Though memories can store tasks |
| A database replacement | SQLite stores metadata; Qdrant stores vectors |
| Real-time collaboration | We're async-focused (designed for AI and teams across zones) |

Fold complements these tools but doesn't replace them.

---

## Next Steps

- **[Getting Started](./Getting-Started.md)** — Install and run Fold locally or in Docker
- **[Configuration](./Configuration.md)** — Set up auth, LLM providers, git integration
- **[Core Concepts](./Core-Concepts.md)** — Understand memories, embeddings, and the knowledge graph
- **[API Reference](./API-Reference.md)** — Complete REST API documentation
- **[MCP Tools](./MCP-Tools-Reference.md)** — AI agent integration and available tools
- **[Deployment](./Deployment-Operations.md)** — Production setup, scaling, monitoring
