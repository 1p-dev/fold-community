# Fold Documentation

Complete documentation for Fold, a holographic memory system for development teams and AI agents.

## 📖 Documentation Map

**Start here:** [Overview & Concepts](./Overview-Concepts.md) — Understand what Fold is and why it matters

### For Everyone

1. **[Overview & Concepts](./Overview-Concepts.md)** (45 min read)
   - What is Fold?
   - Why "holographic"?
   - **AI benefits** (huge focus)
   - How it works
   - Key features
   - Architecture overview
   - Memory types
   - Fold vs. traditional approaches

2. **[Getting Started](./Getting-Started.md)** (15 min)
   - Install with Docker (recommended)
   - Install for local development
   - First steps: connect a repo
   - Connect Claude Code
   - Troubleshooting setup issues

### For DevOps & Operators

3. **[Configuration](./Configuration.md)** (30 min)
   - Environment variables (all required & optional)
   - LLM provider setup (Gemini, Anthropic, OpenAI, OpenRouter, Ollama)
   - Auth providers (Google, GitHub, corporate OIDC)
   - Git integration (GitHub/GitLab webhooks)
   - Database & storage setup
   - Embedding models
   - Advanced configuration
   - Provider-specific setup guides

4. **[Connected Accounts](./Connected-Accounts.md)** (10 min)
   - Link GitHub/GitLab accounts via OAuth
   - Multiple accounts per user
   - Using connected accounts when creating projects
   - MCP integration for Claude Code
   - Managing and disconnecting accounts

5. **[Deployment & Operations](./Deployment-Operations.md)** (45 min)
   - Production architecture
   - Docker Compose (production-grade)
   - Nginx reverse proxy
   - Database management (PostgreSQL migration)
   - Qdrant scaling
   - Monitoring & observability (Prometheus, Grafana)
   - Performance tuning
   - Backup & disaster recovery
   - Security hardening
   - Scaling strategies
   - Operational checklists

### For Developers & Architects

6. **[Core Concepts](./Core-Concepts.md)** (40 min)
   - What is a memory?
   - Memory types deep dive
   - How embeddings & vectors work
   - The knowledge graph
   - Link types and relationships
   - How semantic search works
   - File attachments
   - Content hashing
   - AI-suggested links

7. **[API Reference](./API-Reference.md)** (30 min reference)
   - REST API for all endpoints
   - Authentication endpoints
   - Project management
   - Memory CRUD operations
   - Search & context queries
   - Knowledge graph traversal
   - Repositories & webhooks
   - File attachments
   - AI sessions
   - Health & monitoring
   - Complete curl examples
   - [Project Runtime API](./Project-Runtime-API.md) for pause, health, and token usage contracts

### For AI Integration (Claude, Cursor, Windsurf)

8. **[MCP Tools Reference](./MCP-Tools-Reference.md)** (25 min)
   - What is MCP and why it matters
   - Setup instructions (Claude Code, Cursor, Windsurf)
   - Complete MCP tools reference (11 tools)
   - Tool descriptions & examples
   - Common workflows
   - Tool integration patterns
   - Best practices
   - Error handling
   - Debugging tips

### Advanced & Specialised Topics

9. **[Advanced Topics](./Advanced-Topics.md)** (20 min)
   - Metadata sync (bidirectional)
   - Knowledge graph traversal deep dive
   - AI-suggested links
   - Batch operations
   - Workspace mapping for AI agents
   - Custom embedding models
   - Custom LLM models
   - Database sharding (large scale)
   - Webhook reliability
   - Multi-tenant setup
   - Custom authentication

10. **[Troubleshooting & FAQ](./Troubleshooting-FAQ.md)** (reference)
   - Installation issues
   - Authentication problems
   - Git integration issues
   - Search problems
   - AI & Claude integration troubleshooting
   - Performance optimization
   - Webhook issues
   - LLM & embedding errors
   - FAQ (common questions)
   - Getting help & bug reports

---

## 🚀 Quick Start Paths

### I just want to try Fold locally

1. Read: [Getting Started](./Getting-Started.md) → Option 1 (Docker)
2. Follow the steps → You're running in 5 minutes
3. Read: [Overview](./Overview-Concepts.md) to understand what you have

### I want to use Fold with Claude Code

1. Get running: [Getting Started](./Getting-Started.md)
2. Connect a repo
3. Read: [MCP Tools Reference](./MCP-Tools-Reference.md)
4. Use Fold from Claude Code

### I'm setting up Fold for my team

1. Read: [Overview](./Overview-Concepts.md) — understand the benefits
2. Setup: [Getting Started](./Getting-Started.md) + [Configuration](./Configuration.md)
3. Deploy: [Deployment & Operations](./Deployment-Operations.md)
4. Integrate: [MCP Tools](./MCP-Tools-Reference.md) for your team's AI agents

### I'm operating Fold in production

1. Review: [Deployment & Operations](./Deployment-Operations.md)
2. Reference: [Configuration](./Configuration.md) for all settings
3. Monitor: Refer to Deployment section on observability
4. Troubleshoot: [Troubleshooting](./Troubleshooting-FAQ.md)
5. Scale: [Advanced Topics](./Advanced-Topics.md) for sharding/clustering

### I'm building something with Fold's API

1. Understand: [Core Concepts](./Core-Concepts.md)
2. Reference: [API Reference](./API-Reference.md)
3. Integrate: [MCP Tools](./MCP-Tools-Reference.md) if building AI features
4. Advanced: [Advanced Topics](./Advanced-Topics.md) for complex queries

---

## 📚 Documentation by Role

### Product Managers / Team Leads

- [Overview](./Overview-Concepts.md) — Understand the value
- [Getting Started](./Getting-Started.md) — See it working
- [MCP Tools](./MCP-Tools-Reference.md) — Understand AI integration

### Backend Developers / Architects

- [Overview](./Overview-Concepts.md) — Full picture
- [Core Concepts](./Core-Concepts.md) — Deep understanding
- [API Reference](./API-Reference.md) — Implementation details
- [Advanced Topics](./Advanced-Topics.md) — Complex features

### DevOps / Infrastructure Engineers

- [Getting Started](./Getting-Started.md) — Quick setup
- [Configuration](./Configuration.md) — All settings
- [Deployment & Operations](./Deployment-Operations.md) — Production guide
- [Troubleshooting](./Troubleshooting-FAQ.md) — Common issues

### AI / ML Engineers

- [Overview](./Overview-Concepts.md) — AI benefits section
- [Core Concepts](./Core-Concepts.md) — How embeddings work
- [MCP Tools](./MCP-Tools-Reference.md) — Integration patterns
- [Advanced Topics](./Advanced-Topics.md) — Custom models

### Full-Stack Developers Using Fold

- [Getting Started](./Getting-Started.md) — Get it running
- [Core Concepts](./Core-Concepts.md) — Understand the system
- [API Reference](./API-Reference.md) — Use the API
- [MCP Tools](./MCP-Tools-Reference.md) — Use with Claude Code
- [Troubleshooting](./Troubleshooting-FAQ.md) — Fix issues

---

## 🎯 Common Tasks

### "How do I start Fold?"
→ [Getting Started](./Getting-Started.md)

### "How do I connect Claude Code to Fold?"
→ [MCP Tools Reference](./MCP-Tools-Reference.md) → Setup Instructions

### "How do I create a new project?"
→ [Getting Started](./Getting-Started.md) → First Steps

### "What are the authentication options?"
→ [Configuration](./Configuration.md) → Auth Providers

### "How do I set up for production?"
→ [Deployment & Operations](./Deployment-Operations.md)

### "How does semantic search work?"
→ [Core Concepts](./Core-Concepts.md) → Search & Retrieval

### "What's the difference between memories?"
→ [Core Concepts](./Core-Concepts.md) → Memory Types

### "Can I use Fold for multiple teams?"
→ [Advanced Topics](./Advanced-Topics.md) → Multi-Tenant Setup

### "Something's broken, help!"
→ [Troubleshooting & FAQ](./Troubleshooting-FAQ.md)

### "How do I scale Fold?"
→ [Deployment & Operations](./Deployment-Operations.md) → Scaling

---

## 📖 Reading Order Recommendations

**First time with Fold (30 min):**
1. [Overview](./Overview-Concepts.md) — 15 min
2. [Getting Started](./Getting-Started.md) — 15 min

**Getting productive (2 hours):**
1. [Overview](./Overview-Concepts.md)
2. [Getting Started](./Getting-Started.md)
3. [Configuration](./Configuration.md) (skim)
4. [MCP Tools](./MCP-Tools-Reference.md) (if using with Claude)

**Deep dive (4+ hours):**
1. [Overview](./Overview-Concepts.md)
2. [Core Concepts](./Core-Concepts.md)
3. [API Reference](./API-Reference.md)
4. [MCP Tools](./MCP-Tools-Reference.md)
5. [Configuration](./Configuration.md)
6. [Deployment](./Deployment-Operations.md)

**Ops setup (3 hours):**
1. [Getting Started](./Getting-Started.md)
2. [Configuration](./Configuration.md)
3. [Deployment](./Deployment-Operations.md)
4. [Troubleshooting](./Troubleshooting-FAQ.md) (bookmark)

---

## 💡 Key Concepts to Understand

- **Holographic Memory**: Any fragment can reconstruct full context
- **Memories**: Building blocks of knowledge (code, decisions, sessions, specs)
- **Knowledge Graph**: Memories are linked by type (modifies, implements, causes, etc.)
- **Semantic Search**: Find meaning, not keywords
- **Embeddings**: Vector representations of text for similarity matching
- **Memory Decay**: ACT-R inspired model where memory strength decays over time but is boosted by retrieval frequency - recent and frequently-accessed memories surface higher in search results
- **MCP**: Protocol for AI agents to access Fold
- **Git Integration**: Auto-index repos, webhooks keep memories in sync

---

## 🔗 External Resources

- **GitHub**: https://github.com/1p-dev/fold-community-community
- **Web UI**: https://github.com/1p-dev/fold-community-community-ui
- **MCP Protocol**: https://modelcontextprotocol.io/
- **Qdrant**: https://qdrant.tech/
- **Claude Code**: https://claude.com/claude-code
- **References (A-MEM, SDM, HRR, VSA, Zettelkasten)**: [Overview & Concepts](./Overview-Concepts.md#references)
- **A-MEM Paper**: https://arxiv.org/abs/2502.12110

---

## 📝 Document Updates

These docs are maintained alongside the codebase. If you find:
- **Inaccuracies**: Please open an issue
- **Missing information**: Please suggest additions
- **Confusing explanations**: Please let us know
- **Examples that don't work**: Please report them

GitHub Issues: https://github.com/1p-dev/fold-community-community/issues
