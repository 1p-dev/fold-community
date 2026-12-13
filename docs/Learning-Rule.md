# The Learning Rule — Prove It or Lose It

AI agents forget everything between sessions. This rule ensures lessons actually persist.

---

## The Problem

Agents say "I'll remember that for next time" — but they won't. Short-term memory gets rotated and lost. Every session starts fresh. Without explicit persistence, knowledge dies.

## The Rule

When you learn something new:

1. **NEVER say "I'll remember that"** without immediately explaining WHERE you persisted it
2. **Short-term memory is NOT sufficient** — it gets rotated and lost
3. You **MUST** persist lessons in one of:
   - **Core files** (`MEMORY.md`, `TOOLS.md`, `AGENTS.md`) — for permanent, always-loaded knowledge
   - **A file registered with Fold** — for searchable long-term storage (using `remember.sh` or the MCP `memory_add` tool)
4. After persisting, **state explicitly** where you wrote it:
   - ✅ "Added to TOOLS.md under Lessons"
   - ✅ "Written to memory/2026-02-14.md and registered with Fold"
   - ❌ "I'll keep that in mind" — this is a lie
   - ❌ "Noted" — noted where? Say it or admit you didn't

## The Test

> If you restart right now, would future-you find this knowledge?
>
> If not, you haven't learned it.

## Where to Persist

| What you learned | Where to put it |
|---|---|
| How a tool works, gotchas, flags | `TOOLS.md` |
| Team conventions, workflows, contacts | `AGENTS.md` |
| Project-specific facts, decisions, context | `MEMORY.md` or a Fold memory file |
| One-off findings during a task | A dated memory file registered with Fold |

## For Agent Developers

If you're setting up an agent to use Fold, add this rule to your agent's `AGENTS.md` or equivalent config file. It should be loaded at the start of every session.

### Template (copy into your agent config)

```markdown
### 🧠 Learning Rule — Prove It or Lose It
When you learn something new:
1. NEVER say "I'll remember that for next time" without explaining WHERE you persisted it
2. Short-term memory is NOT sufficient — it gets rotated and lost
3. Persist lessons in core files (MEMORY.md, TOOLS.md, AGENTS.md) or a file registered with Fold
4. After persisting, state explicitly where you wrote it
5. If you catch yourself saying "I'll keep that in mind" or "noted" — STOP. Write it down or admit you didn't.

The test: If you restart right now, would future-you find this knowledge? If not, you haven't learned it.
```

---

## See Also

- [Agent Setup](./Agent-Setup.md) — Getting your agent connected to Fold
- [OpenClaw Integration](./OpenClaw-Integration.md) — Memory scripts for OpenClaw agents
- [Claude Code Integration](./Claude-Code-Integration.md) — MCP-based memory for Claude Code
