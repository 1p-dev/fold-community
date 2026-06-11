---
name: fold-projects
description: "Create, list, configure, and delete Fold projects. Use when the user wants to add a new project (local folder or GitHub/GitLab repo), change include/exclude patterns, manage webhook registration, set the branch, or list/inspect existing projects. Trigger on 'add a fold project', 'create project in fold', 'change include patterns', 'fold project settings', 'connect repo to fold', 'list fold projects'."
---

# Fold: Projects

A Fold project is the unit of indexing. Each project has its own Qdrant collection, its own job queue entries, and its own include/exclude pattern set.

## Project shape

A project is a row in `projects` with these fields that matter operationally:

- `id` — UUID
- `slug` — human-readable handle (e.g. `my-project`)
- `name` — display name
- `provider` — `local`, `github`, or `gitlab`
- `root_path` — **required**. For local: absolute disk path. For remote: where Fold clones the repo on the server.
- `remote_owner` / `remote_repo` / `remote_branch` — for remote projects
- `access_token` — optional, for private remote repos
- `include_patterns` / `exclude_patterns` — JSON arrays of globs

`provider`, `root_path`, and (for remote) the remote fields are immutable post-create in practice — change them by deleting and recreating.

## Create a project (local)

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "slug": "my-notes",
    "name": "My Notes",
    "provider": "local",
    "root_path": "/data/projects/my-notes"
  }' \
  http://localhost:8765/projects
```

The directory must exist and be readable by the Fold process (uid 999 in Docker). Slug must match `^[a-z0-9][a-z0-9-]*$`.

## Create a project (remote — GitHub/GitLab)

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "slug": "my-repo",
    "name": "My Repo",
    "provider": "github",
    "remote_owner": "myorg",
    "remote_repo": "my-repo",
    "remote_branch": "main",
    "root_path": "/data/clones/my-repo"
  }' \
  http://localhost:8765/projects
```

Post-create, the worker:
1. Clones the repo to `root_path` (if not already there).
2. Creates the Qdrant collection.
3. Registers a webhook (best-effort, non-blocking) so future pushes trigger reindex.
4. Queues an initial `index_repo` job.

If the connected account isn't set up yet, see `connect_account` in MCP or the UI's Connections page.

### MCP shortcut for GitHub

If the user is connected via OAuth, use the MCP `github_project_create` tool — it lists repos via `list_repos`, picks one, and creates the project in one call. Always confirm the branch first.

## List projects

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects
```

Returns id, slug, name, provider, status, last index time, member count.

## Inspect a project

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/$SLUG
```

For deep stats (memory count, vector count, job history) use MCP `project_stats` or:

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/$SLUG/stats
```

## Update include/exclude patterns

```bash
curl -X PATCH -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "include_patterns": ["**/*.rs", "**/*.md"],
    "exclude_patterns": ["**/target/**", "**/node_modules/**"]
  }' \
  http://localhost:8765/projects/$SLUG
```

**Pattern change auto-triggers a reindex.** This is the supported way to refresh what's indexed. Safety ignores (`.git`, common build dirs, binary types) are enforced regardless of patterns. The default include is permissive (index everything not safety-ignored).

## Delete a project (destructive — confirm first)

```bash
curl -X DELETE -H "Authorization: Bearer $TOKEN" http://localhost:8765/projects/$SLUG
```

Drops the Qdrant collection, removes memories, cancels in-flight jobs. **Always confirm with the user before calling — there is no undo.**

## Webhook management

For remote projects:

```bash
# Check webhook status
curl -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/projects/$SLUG/webhook

# Re-register if missing
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/projects/$SLUG/webhook
```

Webhooks fire on push and PR events. Push events trigger an `index_repo` job for the changed files; PR events index the diff and create commit-summary memories.

## Branch confirmation

When the user references a remote project without naming the branch, default to `main` but **say so explicitly**. If they later say "but we use `master`", recreate the project — branch isn't editable.

## Common follow-ups

- After creating a project, the first index takes minutes to hours depending on size — direct the user to `fold-indexing` to monitor progress.
- If creation succeeded but no memories appear, check `fold-troubleshooting` (Qdrant collection, provider config, job failures).
- To search the new project, use `fold-search`.
