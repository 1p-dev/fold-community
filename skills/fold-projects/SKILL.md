---
name: fold-projects
description: "Create, list, configure, and delete Fold projects. Use when the user wants to add a new project (local folder or GitHub repo), change include/exclude patterns, manage webhook registration, set the branch, or list/inspect existing projects. Trigger on 'add a fold project', 'create project in fold', 'change include patterns', 'fold project settings', 'connect repo to fold', 'list fold projects'."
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

`provider` and (for remote) the remote fields are immutable post-create in practice — change them by deleting and recreating. `root_path` is immutable on the generic update path, but a **local** project can be moved to a new directory with the dedicated relocate endpoint (see [Relocate a local project](#relocate-a-local-project-move-root_path)) — no delete/recreate, and nothing is re-embedded.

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

Admins can root a local project anywhere except `/proc`, `/sys` and `/dev`. A non-admin can only root one at or under a folder listed in the server setting `FOLD_LOCAL_ROOTS` (a list split like `PATH`); with it unset, only admins can create local projects, and the refusal (403) names the setting. GitHub and GitLab projects are not affected.

## Create a project (remote — GitHub)

> **GitLab is not fully supported yet.** From 0.6.4, Fold refuses repository and branch lists, commit sync and commit history for GitLab, and says so. Do not use a self-hosted GitLab with it. On 0.6.3 and earlier, do not connect a GitLab account or add a GitLab project or token. If you connected a GitLab account, added a GitLab project or token, or signed in to Fold with GitLab on 0.6.3 or earlier, replace that GitLab token: it may have been sent to another service.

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

If the connected account isn't set up yet, connect it from a signed-in browser session in the Fold UI's Connections page.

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

> **Fold 0.6.3 and earlier skip every folder named `packages` inside a project.** Nothing inside one is indexed, and no setting changes that. 0.6.4 and later index them, apart from installed dependencies.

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

## Relocate a local project (move `root_path`)

For **local** projects only. Changes where the project's files live on disk without a delete/recreate and without re-embedding.

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{ "new_root_path": "/data/workspaces/new-location/fold" }' \
  http://localhost:8765/projects/$SLUG/relocate
```

Move the files to the new location **first**, then call this. The new directory must exist and be readable by the Fold process (uid 999 in Docker) — a missing or unreadable path is rejected with 400 and nothing changes.

Why it's a metadata operation: memories store paths **relative** to `root_path` and are keyed by `slug + relative path`, so as long as the same files exist at the same relative paths under the new root, every memory, vector, and Qdrant point stays valid. By default the endpoint just swaps `root_path` and re-points the file watcher — no re-scan, no job.

- **Default is metadata-only.** For a clean move (files already at the same relative paths) that's all you need.
- **`reindex` (optional, default `false`).** Set `true` to also queue an **incremental** reconcile — it hash-skips unchanged files (zero LLM/embedding calls) and prunes anything that didn't make the move. Use it if files may have been added, changed, or left behind. This is the same work as the standalone reconcile, so you can equivalently call `POST /projects/$SLUG/reindex` afterward. **Never pass `force`** — that would needlessly re-embed everything.

  ```bash
  curl -X POST -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
    -d '{ "new_root_path": "/data/workspaces/new/fold", "reindex": true }' \
    http://localhost:8765/projects/$SLUG/relocate
  ```

- Remote (`github`/`gitlab`) projects are rejected: their root is a managed clone path, moved by changing the remote, not this endpoint.
- The new root passes the same checks as creation: a non-admin can only move a project to a folder at or under one listed in `FOLD_LOCAL_ROOTS`.
- Response: `{ "project": { … }, "job_id": "…", "message": "…" }`. `job_id` is present only when `reindex: true` queued a reconcile.

There's also an MCP tool for this — **`project_relocate`** (`{ "project": "<id-or-slug>", "new_root_path": "…", "reindex": false }`). It shares the exact same server-side path as the REST endpoint (same guards, same defaults), so agents can relocate without raw REST. Requires write access to the project.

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
