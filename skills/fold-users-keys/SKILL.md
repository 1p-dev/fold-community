---
name: fold-users-keys
description: "Manage Fold users, API tokens, admin bootstrap, ADMIN_API_KEY injection, OIDC providers, and groups. Use when the user wants to add or remove a user, create or revoke an API key, rotate the admin token, set up OAuth login, or manage group-based project access. Trigger on 'add fold user', 'create fold api key', 'rotate fold token', 'fold admin bootstrap', 'fold oidc', 'fold groups', 'give user access to project'."
---

# Fold: Users, Keys, and Auth

Fold has three roles (`Admin`, `Member`, `Viewer`), API tokens for programmatic access, OIDC for browser login, and groups for project access at scale.

## Token format

Every API token looks like `fold_<8-char-prefix>_<secret>`. The prefix is shown in token lists (so you can identify them); the secret is shown **once** at creation and stored hashed (SHA256). If lost, revoke and re-create.

Header: `Authorization: Bearer fold_<prefix>_<secret>`

## Three ways to mint the first admin

### 1. ADMIN_API_KEY env var (recommended)

Generate a fresh key (`fold_<8-char prefix>_<32-char secret>`):

```bash
PREFIX=$(head -c 512 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9' | cut -c1-8)
SECRET=$(head -c 512 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9' | cut -c1-32)
echo "ADMIN_API_KEY=fold_${PREFIX}_${SECRET}"
```

Set it in your `.env` before server boot (replace the placeholder with the generated value):

```env
ADMIN_API_KEY=REPLACE_WITH_GENERATED_TOKEN
```

On startup, Fold:
- Validates the format.
- Hashes it.
- Creates an injected admin user (if not present) and attaches the token.
- Adds that user to the system admin group.

Idempotent. Safe to redeploy with the same key. Changing the value **adds a second key** on the same admin user — the old key keeps full admin rights until you explicitly revoke it (see [Rotation playbook](#rotation-playbook) below).

### 2. Bootstrap endpoint

If `ADMIN_BOOTSTRAP_TOKEN` is set and no admin users exist yet:

```bash
curl -X POST -H "Content-Type: application/json" \
  -d "{\"token\": \"$ADMIN_BOOTSTRAP_TOKEN\", \"email\": \"admin@example.com\", \"name\": \"Admin\"}" \
  http://localhost:8765/auth/bootstrap
```

Returns `200 OK` with `user_id`, `api_token` (shown once — save it), and `message`. One-time only — fails once any admin exists.

### 3. The create-admin.sh helper

`srv/tools/create-admin.sh` inserts an admin user + token directly into the SQLite DB. Useful offline. Reads `.env` for paths.

## Add a regular user

Two paths:

### Manual user (no OIDC)

```bash
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "email": "alice@example.com",
    "display_name": "Alice",
    "role": "member"
  }' \
  http://localhost:8765/users
```

Then create a token for them (see below).

### OIDC sign-in

If OIDC is configured (Zitadel/Google/GitHub), users sign in via the UI and a user record is created automatically on first login. Their role defaults to `viewer` unless OIDC config maps groups to roles.

## Create an API token

Non-admin users create API tokens from a signed-in browser session (in the web UI or with `-b "fold_session=$SESSION_ID"` and a same-origin `Origin` header); API-token auth on `POST /auth/tokens` is limited to unrestricted admin tokens.

With an unrestricted admin token:

```bash
curl -X POST -H "Authorization: Bearer $ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "ci-pipeline",
    "expires_in_days": 90
  }' \
  http://localhost:8765/auth/tokens
```

Response includes the token **once** — capture it immediately.

Admins can mint tokens for other users with `user_id`:

```json
{ "name": "alice-cli", "user_id": "<alice-uuid>" }
```

A token has its user's access unless you limit it. Two optional fields do that, alone or together:

```json
{ "name": "docs-reader", "user_id": "<user-uuid>", "project_ids": ["my-app", "my-docs"], "read_only": true }
```

- `project_ids`: project IDs or slugs the token is limited to. Each must be readable by the token's user; an empty list is refused.
- `read_only`: the token can search and read but not change anything, even for an admin user.

Neither kind can manage tokens, users, groups, providers or connected accounts. Check `project_ids` and `read_only` in the response: older servers ignore both fields and return an unrestricted token without them. `scopes` is accepted for compatibility and has no effect; it does not limit a token.

Full table of what each kind can reach: [Limited and Read-Only Tokens](../../docs/Users-and-API-Keys.md#limited-and-read-only-tokens).

## List and revoke tokens

```bash
# List own tokens
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/auth/tokens

# Revoke
curl -X DELETE -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/auth/tokens/$TOKEN_ID
```

Revocation is immediate.

## List, update, delete users

```bash
# List
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/users

# Get
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/users/$USER_ID

# Update role
curl -X PATCH -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"role": "admin"}' \
  http://localhost:8765/users/$USER_ID

# Delete (destructive — confirm first)
curl -X DELETE -H "Authorization: Bearer $TOKEN" \
  http://localhost:8765/users/$USER_ID
```

Deleting a user revokes their tokens and removes their project memberships.

## Groups (for project access at scale)

Groups are named collections of users. Projects can grant access to a group rather than naming every member.

```bash
# Create group
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name": "backend-team", "description": "Backend engineers"}' \
  http://localhost:8765/groups

# Add member
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"user_id\": \"$USER_ID\"}" \
  http://localhost:8765/groups/$GROUP_ID/members

# Grant group access to a project
curl -X POST -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"group_id\": \"$GROUP_ID\", \"role\": \"member\"}" \
  http://localhost:8765/projects/$SLUG/access
```

Access roles per project: `viewer` (read), `member` (read+write). Admins bypass all checks.

## OIDC configuration

OIDC providers are configured via env vars at server start. Supported: Zitadel, Google, GitHub. Each needs:

```env
OIDC_<PROVIDER>_CLIENT_ID=...
OIDC_<PROVIDER>_CLIENT_SECRET=...
OIDC_<PROVIDER>_ISSUER=...     # for discovery-based providers
OIDC_<PROVIDER>_REDIRECT_URL=https://fold.example.com/auth/<provider>/callback
```

After setting, restart the server. Login flow:

1. UI hits `/auth/<provider>/login`
2. User redirected to provider
3. Callback to `/auth/<provider>/callback` exchanges code for token
4. User record created or fetched, session cookie set
5. UI shows logged-in state

For agents — OIDC is for browser users; agents should always use API tokens.

## Connected accounts (for remote repo OAuth, not login)

This is a separate concept: a user can connect their GitHub account so Fold can clone private repos and register webhooks on their behalf.

> **GitLab is not fully supported yet.** From 0.6.4, Fold refuses repository and branch lists, commit sync and commit history for GitLab, and says so. Do not use a self-hosted GitLab with it. On 0.6.3 and earlier, do not connect a GitLab account or add a GitLab project or token. If you connected a GitLab account, added a GitLab project or token, or signed in to Fold with GitLab on 0.6.3 or earlier, replace that GitLab token: it may have been sent to another service.

```bash
# List
curl -H "Authorization: Bearer $TOKEN" http://localhost:8765/auth/connections
```

Linking a GitHub or GitLab account requires a signed-in browser session in the Fold web UI (`/auth/connect/:provider` refuses API tokens). MCP exposes `list_connections` to inspect existing connections.

## Rotation playbook

To rotate `ADMIN_API_KEY` (changing the env var **adds** a new key; it does **not** revoke the old one):

1. Generate a new key in the right format (`fold_<8-char prefix>_<32-char secret>`).
2. Update `ADMIN_API_KEY` in `.env` and restart the server.
3. Update any CI/agents to use the new key.
4. List the injected admin's tokens with the new key, find the old key's `id` by its `token_prefix` (the 8 characters after `fold_`), and revoke it immediately:

```bash
# List tokens for the injected admin (shows id, token_prefix, created_at, revoked_at)
curl -H "Authorization: Bearer $NEW_ADMIN_API_KEY" \
  http://localhost:8765/auth/tokens

# Revoke the old key by its id (immediate)
curl -X DELETE -H "Authorization: Bearer $NEW_ADMIN_API_KEY" \
  "http://localhost:8765/auth/tokens/$OLD_TOKEN_ID"
```

To rotate a regular token: create a new one from a signed-in browser session (or via an unrestricted admin token with `user_id`) → update consumers → revoke old (`DELETE /auth/tokens/$OLD_TOKEN_ID`).

## Permissions cheat sheet

| Action | Required role |
|---|---|
| Read and list project memories | `viewer` on the project (or admin) |
| Create memories, trigger reindex | `member` on the project (or admin) |
| Create projects (local, GitHub, GitLab) | `admin` (unrestricted token or browser session) |
| Relocate local projects | `admin`; a non-admin member only at or under a folder listed in `FOLD_LOCAL_ROOTS` (unrestricted token or browser session) |
| Create users, groups, manage roles | `admin` |
| Bootstrap | only when no admin exists |
