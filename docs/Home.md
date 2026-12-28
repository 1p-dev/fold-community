# Fold Documentation

Welcome to Fold — a **holographic memory system** for development teams and AI agents.

---

## What is Fold?

Fold captures your codebase, team decisions, and project history in a searchable knowledge base where any fragment can reconstruct full context. Ask natural language questions and get relevant code, decisions, and context back instantly.

**Perfect for:**
- Teams that need institutional memory
- AI agents (Claude, Cursor, Windsurf) that need project context
- Onboarding and knowledge transfer
- Finding patterns and previous solutions

---

## Quick Links

**First time here?** Start with [Overview & Concepts](./Overview-Concepts.md) (15 min read)

**Want to get it running?** [Getting Started](./Getting-Started.md) (Docker or local)

**Looking for something specific?**

| I want to... | Read this |
|---|---|
| Understand what Fold does | [Overview & Concepts](./Overview-Concepts.md) |
| See references | [References](./Overview-Concepts.md#references) |
| Install and run Fold | [Getting Started](./Getting-Started.md) |
| Set up auth, LLM, git integration | [Configuration](./Configuration.md) |
| Manage users and API keys | [Users and API Keys](./Users-and-API-Keys.md) |
| Link GitHub accounts | [Connected Accounts](./Connected-Accounts.md) |
| Learn how it works technically | [Core Concepts](./Core-Concepts.md) |
| Use the REST API | [API Reference](./API-Reference.md) |
| Pause indexing or inspect project health and token usage | [Project Runtime API](./Project-Runtime-API.md) |
| Connect Claude Code to Fold | [MCP Tools Reference](./MCP-Tools-Reference.md) |
| Deploy to production | [Deployment & Operations](./Deployment-Operations.md) |
| Advanced customization | [Advanced Topics](./Advanced-Topics.md) |
| Fix a problem | [Troubleshooting & FAQ](./Troubleshooting-FAQ.md) |

---

## The Idea in One Sentence

Fold makes any piece of your project knowledge capable of reconstructing the whole picture — like a hologram.

**Example workflow:**
- Search: "How do we handle authentication?"
- Fold returns: auth code + team decisions + sessions where it was built + related security specs
- Result: Complete understanding in seconds, not hours

---

## What People Use Fold For

**Developers:** "Show me how we've solved this before" → Get code patterns, decisions, and context

**DevOps:** Set up git integration, configure LLM providers, deploy to production

**Teams:** Store architectural decisions so they don't disappear when people leave

**AI Agents:** Claude Code queries Fold to understand your codebase, patterns, and conventions before writing code

---

## Start Here Based on Your Role

**🔧 I want to try it locally**
→ [Getting Started](./Getting-Started.md) (Docker setup, 5 minutes)

**🤖 I want to use it with Claude Code**
→ [Getting Started](./Getting-Started.md) then [MCP Tools Reference](./MCP-Tools-Reference.md)

**🏗️ I'm setting up Fold for my team**
→ [Overview & Concepts](./Overview-Concepts.md), [Getting Started](./Getting-Started.md), [Configuration](./Configuration.md), [Deployment & Operations](./Deployment-Operations.md)

**🚀 I'm deploying to production**
→ [Deployment & Operations](./Deployment-Operations.md) (full production guide)

**🔍 Something broke**
→ [Troubleshooting & FAQ](./Troubleshooting-FAQ.md)

---

## The Docs

- **[Overview & Concepts](./Overview-Concepts.md)** — What Fold is, why it matters, how it works (with AI focus)
- **[Getting Started](./Getting-Started.md)** — Installation and first steps
- **[Configuration](./Configuration.md)** — Auth providers, LLM setup, git integration
- **[Users and API Keys](./Users-and-API-Keys.md)** — User management, authentication, API tokens, how files are cut into sections
- **[Connected Accounts](./Connected-Accounts.md)** — Link GitHub accounts for automatic repository access
- **[Core Concepts](./Core-Concepts.md)** — How memories, embeddings, and the knowledge graph work
- **[API Reference](./API-Reference.md)** — Complete REST API documentation
- **[Project Runtime API](./Project-Runtime-API.md)** — Durable project pause, health status, and seven-day token usage
- **[MCP Tools Reference](./MCP-Tools-Reference.md)** — Claude Code and AI agent integration
- **[Deployment & Operations](./Deployment-Operations.md)** — Production setup, scaling, monitoring
- **[Advanced Topics](./Advanced-Topics.md)** — A-MEM tuning, decay configuration, LLM provider setup, performance optimisation
- **[Troubleshooting & FAQ](./Troubleshooting-FAQ.md)** — Common issues and solutions
- **[The Learning Rule](./Learning-Rule.md)** — Why agents must persist what they learn (and how)

Research links for A-MEM, SDM, HRR, VSA, and Zettelkasten are collected in [References](./Overview-Concepts.md#references).

---

## Got Questions?

- **Installation not working?** See [Troubleshooting & FAQ](./Troubleshooting-FAQ.md)
- **How does semantic search work?** See [Core Concepts](./Core-Concepts.md)
- **Need to set up authentication?** See [Configuration](./Configuration.md) and [Users and API Keys](./Users-and-API-Keys.md)
- **Want to use Fold's API?** See [API Reference](./API-Reference.md) and [Users and API Keys](./Users-and-API-Keys.md)
- **How are files cut into sections during indexing?** See [Users and API Keys](./Users-and-API-Keys.md#how-files-are-cut-into-sections)

---

**Questions or feedback?** Open an issue at [github.com/1p-dev/fold-community](https://github.com/1p-dev/fold-community/issues)
