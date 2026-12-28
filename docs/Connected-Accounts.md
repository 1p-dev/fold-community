# Connected Accounts

Fold lets users link their GitHub or GitLab accounts so that repository tokens are managed automatically. Instead of creating and pasting personal access tokens, users authorise through their provider's OAuth flow and Fold stores the resulting token. Multiple accounts per provider are supported -- useful when you have separate personal and work GitHub identities.

> **GitLab is not fully supported yet.** From 0.6.4, Fold refuses repository and branch lists, commit sync and commit history for GitLab, and says so. Do not use a self-hosted GitLab with it. On 0.6.3 and earlier, do not connect a GitLab account or add a GitLab project or token. If you connected a GitLab account, added a GitLab project or token, or signed in to Fold with GitLab on 0.6.3 or earlier, replace that GitLab token: it may have been sent to another service.

---

## How It Works

### GitHub (GitHub App)

```
User signs in with GitHub (first time, before any installation is recorded)
       |
       v
Fold redirects to github.com/apps/<slug>/installations/new
       |
       v
User installs the GitHub App (picks "All repositories" or specific repos)
and authorises their account in one step
       |
       v
GitHub redirects back to Fold with an authorization code + installation_id
       |
       v
Fold exchanges the code for a user access token (ghu_), refresh token (ghr_),
and stores the installation_id
       |
       v
Token is stored in connected_accounts, linked to the user
       |
       v
User selects the account when creating a project
```

Once an installation is recorded, subsequent GitHub sign-ins (`GET /auth/login/:provider`) and account reconnects (`GET /auth/connect/:provider`) redirect to GitHub's standard OAuth authorise URL (`https://github.com/login/oauth/authorize`) so returning users are signed in without landing on the installation page, while preserving the stored `installation_id`. To install the app after uninstalling, install it on another user's account, or change repository access, signed-in users click **Manage repository access** (`GET /auth/connect/:provider?install=true`), which redirects to `/apps/<slug>/installations/new?state=<state>` with the same browser-bound state cookie.

GitHub App tokens expire after 8 hours. Fold automatically refreshes them using the stored refresh token (valid for 6 months). This happens transparently when a project needs repo access.

### GitLab (OAuth)

> **Not fully supported yet:** see the [note at the top](#connected-accounts).

```
User clicks "Connect GitLab" in the UI
       |
       v
Fold redirects to GitLab OAuth consent screen
       |
       v
User authorises the application
       |
       v
GitLab redirects back with an authorization code
       |
       v
Fold exchanges the code for an access token
       |
       v
Token is stored in connected_accounts, linked to the user
```

The token is used for cloning repositories, fetching metadata, and processing webhooks. Projects store a reference to the connected account (via `connected_account_id`) so tokens are always fresh.

---

## Prerequisites

You need a **GitHub App** (not an OAuth App) for GitHub, or a GitLab OAuth Application for GitLab.

### Creating a GitHub App

1. Go to **GitHub > Settings > Developer settings > GitHub Apps > New GitHub App**
2. Fill in:
   - **GitHub App name**: Fold (or any name -- the slug is derived from this)
   - **Homepage URL**: Your Fold frontend URL (e.g. `http://localhost:5173`)
   - **Callback URL**: `<PUBLIC_URL>/auth/callback/github` (e.g. `http://localhost:8765/auth/callback/github`, or your same-origin reverse proxy URL where `/auth/*` routes to the Fold backend). This must match `PUBLIC_URL` in Fold's configuration.
   - **Expire user authorization tokens**: Ticked (recommended)
   - **Request user authorization (OAuth) during installation**: Ticked (enables combined install + auth flow)
   - **Webhook**: Untick "Active" (Fold registers per-repo webhooks via the API instead)
3. Under **Permissions**, grant:
   - **Repository permissions > Administration**: Read and write (for webhook management)
   - **Repository permissions > Contents**: Read-only (for cloning and file access)
   - **Repository permissions > Metadata**: Read-only (always required)
   - **Repository permissions > Webhooks**: Read and write (for registering push/PR webhooks)
   - **Account permissions > Email addresses**: Read-only (for user identification)

4. Click **Create GitHub App**
5. Copy the **Client ID** (starts with `Iv`)
6. Generate a **Client Secret** and copy it
7. Note the **App slug** from the URL (e.g. `https://github.com/apps/my-fold-app` -- the slug is `my-fold-app`)

### Creating a GitLab OAuth Application

> **Not fully supported yet:** see the [note at the top](#connected-accounts).

1. Go to **GitLab > Preferences > Applications** (or Admin Area for self-hosted)
2. Fill in:
   - **Name**: Fold
   - **Redirect URI**: `<PUBLIC_URL>/auth/callback/gitlab`
   - **Scopes**: `read_user`, `api`
3. Save and copy the **Application ID** and **Secret**

---

## Configuration

Add the provider to your environment variables. The naming pattern is `AUTH_PROVIDER_<NAME>_<FIELD>`.

### GitHub (GitHub App)

```bash
AUTH_PROVIDER_GITHUB_TYPE=github
AUTH_PROVIDER_GITHUB_CLIENT_ID=Iv23lixxxxxxxxxx
AUTH_PROVIDER_GITHUB_CLIENT_SECRET=your-client-secret-here
AUTH_PROVIDER_GITHUB_APP_SLUG=my-fold-app
AUTH_PROVIDER_GITHUB_ENABLED=true
```

The `APP_SLUG` is used to build the installation URL (`https://github.com/apps/<slug>/installations/new?state=<state>`) for the first GitHub App sign-in before any installation is recorded and for the signed-in **Manage repository access** flow (`GET /auth/connect/:provider?install=true`). Once an installation is recorded, repeat sign-ins and reconnects use the standard OAuth authorise URL (`https://github.com/login/oauth/authorize`). Without `APP_SLUG`, Fold always uses the standard OAuth authorise URL.

Scopes are not needed for GitHub Apps -- permissions are configured on the App itself in GitHub's settings.

### GitLab

> **Not fully supported yet:** see the [note at the top](#connected-accounts).

```bash
AUTH_PROVIDER_GITLAB_TYPE=gitlab
AUTH_PROVIDER_GITLAB_DISPLAY_NAME=GitLab
AUTH_PROVIDER_GITLAB_ISSUER=https://gitlab.com
AUTH_PROVIDER_GITLAB_CLIENT_ID=your-application-id
AUTH_PROVIDER_GITLAB_CLIENT_SECRET=your-secret
AUTH_PROVIDER_GITLAB_SCOPES=read_user api
AUTH_PROVIDER_GITLAB_ENABLED=true
```

For self-hosted GitLab, set the `ISSUER` to your instance URL. That covers signing in only: repositories on a self-hosted GitLab are not supported yet.

### Scopes and Permissions

**GitHub Apps** do not use OAuth scopes. Instead, permissions are configured on the App itself in GitHub's developer settings. The minimum permissions for Fold are:

| Permission | Level | Purpose |
|------------|-------|---------|
| Repository > Administration | Read and write | Webhook management |
| Repository > Contents | Read-only | Cloning repositories and reading files |
| Repository > Metadata | Read-only | Listing repos and branches |
| Repository > Webhooks | Read and write | Registering push/PR webhooks for auto-indexing |
| Account > Email addresses | Read-only | User identification |

> **Note:** The Webhooks permission is required for Fold to automatically register webhooks when creating projects. Without it, project creation succeeds but webhook registration fails with a 403 error, meaning push events will not trigger re-indexing.

**GitLab** uses OAuth scopes:

| Provider | Minimum Scopes | Full Access Scopes |
|----------|---------------|-------------------|
| GitLab | `read_user` | `read_user api` |

Restart the server after changing environment variables.

---

## Connecting an Account

Linking a GitHub or GitLab account requires a signed-in browser session (`fold_session` cookie). API tokens cannot be used to initiate account linking.

> **Token-only admin installs:** An administrator signed in by API token only (for example via `POST /auth/bootstrap` or `ADMIN_API_KEY`), with new user sign-ups disabled (`AUTH_PROVIDER_<NAME>_ALLOW_NEW_USERS=false`, the default) and no previously linked account, cannot obtain a browser session for that admin account and therefore cannot use one-click account connect. Use a personal access token (the **Manual Token** tab in the UI, or `access_token` in the REST API) instead.

### From the Web UI (GitHub)

1. Open the **Create Project** form and select GitHub as the provider
2. Under **Authentication**, click **Connect GitHub**
3. You are redirected to GitHub's OAuth authorise screen to link your account
4. Authorise the application
5. You are redirected back to Fold with the account now available in the dropdown
6. Select the account and continue creating the project

If you already have connected accounts, you will see a dropdown listing them. Use the "Connect another GitHub account" link below the dropdown to add more.

To install the GitHub App on your account (for example after uninstalling it, or as a second user on an instance that already has an installation) or change which repositories it can access, click **Manage repository access on GitHub** in the project creation form (or **Manage** under **Settings > Accounts**) while signed in with a browser session. Fold redirects through `/auth/connect/github?install=true` with a browser-bound CSRF state so completing an install or reinstall updates the stored `installation_id` and token automatically. If you only edit repositories on an existing installation without GitHub redirecting back, click **Reconnect** to refresh your token.

### From the Web UI (GitLab)

> **Not fully supported yet:** see the [note at the top](#connected-accounts).

1. Open the **Create Project** form and select GitLab as the provider
2. Under **Authentication**, click **Connect GitLab**
3. You are redirected to GitLab's OAuth consent screen
4. Authorise the application
5. You are redirected back to Fold with the account now available in the dropdown

### From the Login Flow

When a user logs in to Fold using GitHub or GitLab as their authentication provider, the OAuth token is automatically stored as a connected account. No extra steps are needed -- the account appears in the project creation dropdown immediately. Signing in with GitLab therefore counts as connecting a GitLab account: see the [note at the top](#connected-accounts).

---

## Managing Connections

### List Connected Accounts

```bash
curl -H "Authorization: Bearer fold_xxx" \
  https://fold.example.com/auth/connections
```

Response:

```json
{
  "connections": [
    {
      "id": "a1b2c3d4",
      "provider": "github",
      "username": "octocat",
      "scopes": "read:user user:email repo",
      "created_at": "2026-02-09T10:00:00Z",
      "updated_at": "2026-02-09T10:00:00Z"
    },
    {
      "id": "e5f6g7h8",
      "provider": "github",
      "username": "work-account",
      "scopes": "read:user user:email repo",
      "created_at": "2026-02-09T11:00:00Z",
      "updated_at": "2026-02-09T11:00:00Z"
    }
  ]
}
```

Tokens are never returned in the response.

### Disconnect an Account

```bash
curl -X DELETE -H "Authorization: Bearer fold_xxx" \
  https://fold.example.com/auth/connections/a1b2c3d4
```

Projects that were created using that account's token retain their copy of the token. Only new project creation is affected.

---

## Using Connected Accounts with Projects

### Web UI

When creating a project with GitHub or GitLab provider, the form shows an **Authentication** section with two modes:

- **Connected Account** -- select from a dropdown of your linked accounts
- **Manual Token** -- paste a personal access token directly (fallback)

Connected Account is the default. If no accounts are linked, the form shows a prominent "Connect GitHub" button.

### REST API

Pass `connected_account_id` instead of `access_token` when creating a project:

```bash
curl -X POST https://fold.example.com/projects \
  -H "Authorization: Bearer fold_xxx" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "My Project",
    "slug": "my-project",
    "provider": "github",
    "root_path": "/data/projects/my-project",
    "remote_owner": "my-org",
    "remote_repo": "my-repo",
    "connected_account_id": "a1b2c3d4"
  }'
```

If both `access_token` and `connected_account_id` are provided, the manual token takes priority.

### MCP (Claude Code)

Two MCP tools support connected accounts:

**`list_connections`** -- lists the user's connected accounts:

```json
{
  "name": "list_connections",
  "arguments": {}
}
```

Returns the same format as the REST endpoint.

**`github_project_create`** -- accepts `connected_account_id`:

```json
{
  "name": "github_project_create",
  "arguments": {
    "repo_url": "https://github.com/my-org/my-repo",
    "name": "My Project",
    "connected_account_id": "a1b2c3d4"
  }
}
```

A typical Claude Code workflow:
1. Call `list_connections` to see available accounts
2. Pick the appropriate account (or ask the user)
3. Use `list_branches` to verify the correct branch (repositories may use `main`, `master`, `develop`, or another default). Confirm with the user before proceeding.
4. Pass `connected_account_id` and the confirmed `branch` to `github_project_create`

---

## Multiple Accounts

Users can connect as many accounts as needed. Common scenarios:

| Scenario | Setup |
|----------|-------|
| Personal and work GitHub | Connect both accounts, pick the right one per project |
| Organisation with multiple orgs | Install the GitHub App on each org, granting access to the repos you need |

Each connected account is scoped to a single provider identity. The same GitHub user cannot be connected twice (the token is updated on re-authentication instead).

---

## Security

### Token Storage

Connected account tokens are stored in the `connected_accounts` table in SQLite. They are not encrypted at rest beyond the database-level protections. For production deployments, ensure:

- The database file has restricted permissions
- The server runs behind HTTPS
- The `PUBLIC_URL` uses `https://` (session cookies are marked Secure when this is set)

### Token Lifecycle

- **Created**: when the user completes the OAuth/install flow (connect or login)
- **Refreshed automatically**: GitHub App user tokens (`ghu_`) expire after 8 hours. Fold checks expiry before each use and refreshes via the stored refresh token (`ghr_`, valid for 6 months). The refresh happens transparently.
- **Updated on re-auth**: when the user re-authenticates with the same provider identity, the token and refresh token are replaced
- **Referenced by projects**: projects store a `connected_account_id` rather than copying the token, so they always use the latest refreshed token
- **Deleted**: when the user disconnects the account via the UI or API

### Scope of Access

The `connected_account_id` is validated against the authenticated user -- you can only use your own connected accounts. The server verifies ownership before returning the token.

### Query Parameter Authentication

The connect flow uses `?token=fold_xxx` as a query parameter because browser redirects cannot set Authorization headers. This is only used for the initial redirect to the OAuth provider. The token is not logged by Fold, but may appear in server access logs. For production, ensure access logs are secured.

---

## Troubleshooting

**"Auth provider: github" not found**

The GitHub provider is not configured. Add the `AUTH_PROVIDER_GITHUB_*` environment variables and restart the server.

**"Not authenticated" when clicking Connect**

The connect link must include your API token. If you are logged in via bootstrap token and the link does not include `?token=`, the server cannot identify you. Check that the frontend is passing the token correctly.

**OAuth callback fails**

- Verify the callback URL in your GitHub/GitLab OAuth app matches `<PUBLIC_URL>/auth/callback/<provider>`
- Check that `PUBLIC_URL` in your `.env` points to the backend (e.g. `http://localhost:8765`), not the frontend
- Ensure `CLIENT_ID` and `CLIENT_SECRET` are correct

**Token does not have access to a repository**

For GitHub Apps, repository access is controlled by the installation, not OAuth scopes. The user (or an organisation admin) must grant the App access to the specific repository via the GitHub App installation settings. Click **Manage repository access on GitHub** in Fold's project creation form (or **Manage** under **Settings > Accounts**) while signed in with a browser session — opening `https://github.com/apps/<slug>/installations/new` directly without going through Fold omits the OAuth `state` parameter, so Fold refuses the callback.

After updating access, reconnect (click "Connect another GitHub account") to get a fresh token that reflects the new permissions.

**Token expired and refresh failed**

GitHub App user tokens expire after 8 hours and are refreshed automatically. If the refresh token itself has expired (after ~6 months), the user must reconnect their account to get new tokens. Check the `refresh_token_expires_at` column in the `connected_accounts` table.

**Connected account not appearing after redirect**

The redirect goes to `/?connected=github`. If you are on a different page, navigate to the project creation form -- the accounts are fetched when the form opens.

---

## Database Schema

The connected accounts table:

```sql
CREATE TABLE connected_accounts (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    provider_user_id TEXT NOT NULL,
    provider_username TEXT NOT NULL,
    access_token TEXT NOT NULL,
    refresh_token TEXT,
    token_expires_at TEXT,
    refresh_token_expires_at TEXT,
    installation_id INTEGER,
    scopes TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(user_id, provider, provider_user_id)
);
```

The unique constraint on `(user_id, provider, provider_user_id)` prevents duplicate connections. Re-authenticating with the same provider identity updates the existing row.

**GitHub App columns:**
- `refresh_token`: the `ghr_` refresh token, used to obtain new access tokens when they expire
- `token_expires_at`: ISO 8601 timestamp when the access token expires (typically 8 hours from issue)
- `refresh_token_expires_at`: ISO 8601 timestamp when the refresh token expires (typically 6 months)
- `installation_id`: the GitHub App installation ID, used for listing accessible repositories

---

## Next Steps

- [Configuration](./Configuration.md) -- full environment variable reference
- [Users and API Keys](./Users-and-API-Keys.md) -- authentication overview and token management
- [MCP Tools Reference](./MCP-Tools-Reference.md) -- Claude Code integration
- [API Reference](./API-Reference.md) -- complete REST API documentation
