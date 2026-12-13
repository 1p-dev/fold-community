# Claude Code Integration

This page provides a template for integrating Fold into Claude Code (or similar agentic coding tools such as Windsurf or Cursor). Add it to your **user-scope** `CLAUDE.md` (at `~/.claude/CLAUDE.md`) so that every session starts with Fold context, regardless of which project you open.

For connecting MCP and running initial setup, see [Getting Started](./Getting-Started.md).

---

## Template

Copy the following into your `~/.claude/CLAUDE.md` (or equivalent global agent instructions file). Adjust to taste.

````markdown
# Global Instructions

## Context Loading at Conversation Start

When starting a new conversation or session, proactively gather context from Fold.

### 1. Check if the project has a Fold section in its CLAUDE.md

If the project's CLAUDE.md (or equivalent agent config) already contains a `## Fold` or `## Remember` section with a project slug, **skip setup** and go straight to searching memories.

If the project has **no Fold section**, check whether it exists in Fold:
1. Call `project_list` to see available projects.
2. If the project is listed, run `setup(project="<slug>")` and follow its instructions to add the Fold config to the project's CLAUDE.md.
3. If the project is **not** listed, it needs to be created first:
   - For GitHub repos: use `list_connections` then `github_project_create`. **Before creating, confirm the correct branch with the user** (repositories may use `main`, `master`, `develop`, or another default). Use `list_branches` to verify.
   - Otherwise: ask the user to create the project via the Fold UI.
   - Once created, run `setup(project="<slug>")`.

Setup only needs to happen once per project. The Fold section in the agent config is the marker that onboarding is complete.

### 2. Load project context

- Use `memory_search` to find relevant memories for the current task
- Use `memory_list` to browse recent memories

### 3. Maintain a related projects list

During setup or when you discover related Fold projects, store their slugs in the project's own CLAUDE.md under a `### Related Fold projects` section. Example:

```markdown
### Related Fold projects
- `my-api-a1b2c3d4` -- API service (shared schemas, auth patterns)
- `my-frontend-e5f6g7h8` -- Frontend app (consumes the API above)
```

This list lets you (and future sessions) search and read files from sibling projects when needed: checking how a shared API is used elsewhere, finding common patterns, or reading upstream type definitions. Use `memory_search` or `file_read` with these slugs as the `project` parameter.

Update the list whenever you encounter a new related project during a session.

### When to check memories
- At the **start of each conversation**: load recent context
- When **switching projects**: load that project's context
- When **asked about previous work**: search memories
- When **stuck or need context**: search Fold (including related projects)
- Before **major implementations**: check for relevant decisions and specs

## Saving Session Progress

For git-indexed projects (GitHub/GitLab), do **not** use `memory_add` for session summaries. Instead, write `build-chat/*.md` files and commit them. Fold indexes these automatically on push.

### When to save
- When the user says "remember", "save progress", "save session", or similar
- Before committing: capture what was done and why
- After context compression: when conversation context is about to be truncated
- At natural breakpoints: finishing a feature, resolving a bug, completing a design discussion
- When important decisions are made: architectural choices, trade-offs, things ruled out

### Procedure
1. Pick a slug: a short kebab-case name describing the session's main topic.
2. Write the file to `build-chat/<slug>.md` with three sections:

```markdown
# <Title>

## Summary
<Short paragraph: what was the goal, what happened, what was the result>

## Transcript
<Compressed chronological walkthrough of the session. Write it as a narrative
of what was done, not a chat log. Include the key back-and-forth, what was
tried, what worked, what failed, and why. Keep it tight but complete enough
that a reader can follow the full story without the original conversation.>

## Decisions
<Bulleted list of every notable choice, decision, or conclusion reached
during the session. Include rationale where it is not obvious. Cover
architectural choices, trade-offs, things that were explicitly ruled out,
and anything a future session should know.>
```

3. Be compressed: strip filler, greetings, and repetition. Keep only what matters.

### When to use `memory_add` instead
Only use `memory_add` / `memory_update` / `memory_delete` for **local-only** (non-git-indexed) projects. For git-indexed projects these tools will fail.
````

---

## What this template does

**Context loading** ensures the agent checks Fold at the start of every session. If a project is already configured, it jumps straight to `memory_search`. If not, it walks through the one-time setup process automatically.

**Related projects** lets the agent cross-reference sibling codebases. When project A depends on project B's API, the agent can search B's memories without the user having to specify where to look.

**Session saving** captures decisions, progress, and context into `build-chat/*.md` files that Fold indexes on the next push. This means future sessions can recall what happened, even after context compression discards the original conversation.

---

## Adapting for other tools

The template targets Claude Code's `CLAUDE.md` format, but the same approach works with:

- **Cursor**: add to `.cursorrules` at the project root
- **Windsurf**: add to `.windsurfrules` at the project root
- **Other MCP-compatible agents**: add to whatever agent instructions file the tool uses

The MCP tool names (`project_list`, `setup`, `memory_search`, etc.) are the same regardless of which tool connects to Fold.

---

## Next steps

- [MCP Tools Reference](./MCP-Tools-Reference.md) for all available Fold tools
- [Getting Started](./Getting-Started.md) for MCP connection setup
- [OpenClaw Integration](./OpenClaw-Integration.md) for filesystem-based agent memory (non-git workflow)
- [Core Concepts](./Core-Concepts.md) for how memories, embeddings, and the knowledge graph work
