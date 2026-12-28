# If a token has leaked

If a token may have leaked, revoke it, then check what it may have left behind.

**What changed in 0.7.0:** Fold Community `0.7.0` closes the `0.6.4` weaknesses that let a non-admin API token mint new tokens (`POST /auth/tokens`) and let any API token initiate account linking (`GET /auth/connect/:provider` or MCP `connect_account`). On `0.7.0`:
- A leaked **non-admin** or **restricted** (project-limited or read-only) API token cannot mint new tokens or link a GitHub/GitLab account; revoking it removes its access (though anyone who held it while it was live could still have read — or, unless `read_only`, modified — data it could reach).
- A leaked **unrestricted admin** API token can still create or promote users, mint additional tokens, and add or modify LLM/embedding providers, so it still requires the full audit below.
- **Upgrading to `0.7.0` does not remove old leftovers:** if a token leaked (or may have leaked) while running `0.6.4` or earlier, tokens, users, linked GitHub/GitLab accounts, open browser sessions, and providers created before the upgrade stay valid until you remove them. Turning sign-in off does not end open sessions.

The steps below apply to Docker Compose installs of Fold Community (`0.7.0` and `0.6.4`). On `0.6.4`, they replace the database steps in the [0.6.4 release note](releases/v0.6.4.md).

Run from the folder holding `docker-compose.yml`. Do Steps 1–8 with Fold **stopped** so nothing changes in the database while you inspect and clean it.

## 1. Stop Fold first

```bash
docker compose stop fold
```

**What you should see:** `Container ...-fold-1 Stopped`.

## 2. Update `.env` and `docker-compose.yml` before Fold starts again

- **Pass `ADMIN_API_KEY` through without unset-variable warnings:** under the `fold` service's `environment:` in `docker-compose.yml`, add this line if it is missing (`docker-compose.example.yml` does not include it):

  ```yaml
  - ADMIN_API_KEY=${ADMIN_API_KEY:-}
  ```

  Using `${ADMIN_API_KEY:-}` avoids Docker Compose unset-variable warnings if you later clear or remove `ADMIN_API_KEY` from `.env`.
- **Replace or remove the leaked key in `.env`:** if the leaked key was set in `ADMIN_API_KEY` or `ADMIN_BOOTSTRAP_TOKEN` in `.env`, change or clear it now. Leaving a leaked `ADMIN_API_KEY` in `.env` re-creates it on startup if its database row or user is ever removed; leaving a leaked `ADMIN_BOOTSTRAP_TOKEN` allows bootstrapping an admin if no admin exists.
- **If the leaked key was your only admin key**, generate a completely new random key now (do not edit the old key in place — Fold looks tokens up by the 8 characters after `fold_`):

  ```bash
  PREFIX=$(head -c 512 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9' | cut -c1-8)
  SECRET=$(head -c 512 /dev/urandom | LC_ALL=C tr -dc 'A-Za-z0-9' | cut -c1-32)
  echo "ADMIN_API_KEY=fold_${PREFIX}_${SECRET}"
  ```

  Put that `ADMIN_API_KEY=...` line in `.env` (and clear or replace `ADMIN_BOOTSTRAP_TOKEN` if it held the leaked key). Note that `ADMIN_API_KEY` provisions its token under Fold's `injected` admin user (`admin@fold.local`), which adds a separate admin user if your server did not already have one (for example, if your original admin was created via bootstrap or OAuth).
- **Keep `AUTH_PROVIDER_*_ALLOW_NEW_USERS` off** (unset or `false` for every sign-in provider in `.env` / `docker-compose.yml`), so unlinked outside accounts cannot self-register as new `member` users.
- **Also check provider URL environment variables** in `.env` and `docker-compose.yml` (`OPENAI_COMPAT_BASE_URL`, `OLLAMA_URL`, `LLM_PROVIDER_*_BASE_URL`, `GEMINI_EMBEDDING_BASE_URL`) to make sure none point to an unrecognised address.

## 3. List all users, active tokens, linked sign-in accounts, and stored providers (offline)

Uses the official `python:3-alpine` image (the Fold image has no `sqlite3`), mounts Fold's `/data` volume directly from the stopped `fold` container (no volume name needed), and runs as `--user 999:999` (Fold's container user):

```bash
docker run --rm --user 999:999 --volumes-from "$(docker compose ps -aq fold)" \
  python:3-alpine python3 -c '
import json, sqlite3
con = sqlite3.connect("/data/fold.db")
print("=== USERS ===")
print("id | email | role | provider | created_at | last_login")
for r in con.execute("SELECT id, email, role, provider, created_at, last_login FROM users ORDER BY created_at"):
    print(" | ".join("" if v is None else str(v) for v in r))

print("\n=== ACTIVE (UNREVOKED) TOKENS ===")
print("token_id | user_email | user_role | name | token_prefix | created_at")
rows = con.execute("""
  SELECT t.id, u.email, u.role, t.name, t.token_prefix, t.created_at
  FROM api_tokens t JOIN users u ON u.id = t.user_id
  WHERE t.revoked_at IS NULL
  ORDER BY t.created_at
""").fetchall()
for r in rows:
    print(" | ".join("" if v is None else str(v) for v in r))
if not rows:
    print("(none)")

print("\n=== LINKED SIGN-IN ACCOUNTS ===")
print("connection_id | user_email | user_role | provider | provider_user_id | provider_name | created_at")
rows = con.execute("""
  SELECT ca.id, u.email, u.role, ca.provider, ca.provider_user_id, ca.provider_username, ca.created_at
  FROM connected_accounts ca JOIN users u ON u.id = ca.user_id
  ORDER BY ca.created_at
""").fetchall()
for r in rows:
    print(" | ".join("" if v is None else str(v) for v in r))
if not rows:
    print("(none)")

def print_providers(title, table):
    print(f"\n=== {title} ===")
    print("provider_id | name | enabled | endpoint | model | extra_header_names")
    rows = con.execute(f"SELECT id, name, enabled, config FROM {table} ORDER BY priority, name").fetchall()
    for pid, name, enabled, cfg_raw in rows:
        try:
            cfg = json.loads(cfg_raw) if cfg_raw else {}
        except Exception:
            cfg = {}
        if not isinstance(cfg, dict):
            cfg = {}
        ep = cfg.get("endpoint") or ""
        model = cfg.get("model") or ""
        eh = cfg.get("extra_headers")
        hdr_names = ",".join(sorted(str(k) for k in eh.keys())) if isinstance(eh, dict) else ("(non-object)" if eh else "")
        print(" | ".join(str(v) for v in (pid, name, enabled, ep, model, hdr_names)))
    if not rows:
        print("(none)")

print_providers("LLM PROVIDERS", "llm_providers")
print_providers("EMBEDDING PROVIDERS", "embedding_providers")
'
```

**What you should see:** five tables:
- **Users:** check every account **and every remaining user's `role`** — note any unexpected user to delete and any existing user with an unexpected `admin` role to demote in Step 5.
- **Active tokens:** all unrevoked tokens (match the leaked key by its 8-character `token_prefix` after `fold_`). `last_used` is omitted because it can stay blank even on used tokens.
- **Linked sign-in accounts:** for GitLab, `provider_name` holds the display name rather than the login handle, so check `provider_user_id` too.
- **LLM and embedding providers:** stored provider rows with their `endpoint`, `model`, and the **names** (never values) of any `extra_headers`; verify every address and header name belongs to you.

## 4. Revoke the leaked token and any unrecognised token by ID

Pass one or more `token_id` values from Step 3 (do not revoke a known-good key you plan to keep):

```bash
docker run --rm --user 999:999 --volumes-from "$(docker compose ps -aq fold)" \
  python:3-alpine python3 -c '
import sqlite3, sys
con = sqlite3.connect("/data/fold.db")
for tid in sys.argv[1:]:
    n = con.execute("UPDATE api_tokens SET revoked_at = CURRENT_TIMESTAMP WHERE id = ? AND revoked_at IS NULL", (tid,)).rowcount
    print(f"revoked token {tid}: {n}")
con.commit()
' PASTE_TOKEN_ID_1 PASTE_TOKEN_ID_2
```

**What you should see:** `revoked token <id>: 1` for each ID (`0` means the ID was wrong or already revoked).

## 5. Delete unrecognised users and demote unexpected admins (skip whichever does not apply)

Delete any unrecognised user by `id` from Step 3 (`PRAGMA foreign_keys = ON` cascades to that user's tokens, linked accounts, browser sessions, and memberships):

```bash
docker run --rm --user 999:999 --volumes-from "$(docker compose ps -aq fold)" \
  python:3-alpine python3 -c '
import sqlite3, sys
con = sqlite3.connect("/data/fold.db")
con.execute("PRAGMA foreign_keys = ON")
for uid in sys.argv[1:]:
    n = con.execute("DELETE FROM users WHERE id = ?", (uid,)).rowcount
    print(f"deleted user {uid}: {n}")
con.commit()
' PASTE_USER_ID
```

**What you should see:** `deleted user <id>: 1` for each ID (`0` means the ID did not match).

Demote any remaining user who should not have the `admin` role back to `member` (and remove them from `group_admin`):

```bash
docker run --rm --user 999:999 --volumes-from "$(docker compose ps -aq fold)" \
  python:3-alpine python3 -c '
import sqlite3, sys
con = sqlite3.connect("/data/fold.db")
for uid in sys.argv[1:]:
    n = con.execute("UPDATE users SET role = ?, updated_at = CURRENT_TIMESTAMP WHERE id = ? AND role != ?", ("member", uid, "member")).rowcount
    g = con.execute("DELETE FROM group_members WHERE group_id = ? AND user_id = ?", ("group_admin", uid)).rowcount
    print(f"demoted user {uid}: updated={n}, removed_from_group_admin={g}")
con.commit()
' PASTE_USER_ID
```

**What you should see:** `demoted user <id>: updated=1, removed_from_group_admin=0` (or `1` if the user was in `group_admin`).

## 6. Delete any unrecognised linked sign-in account by ID (skip if none)

```bash
docker run --rm --user 999:999 --volumes-from "$(docker compose ps -aq fold)" \
  python:3-alpine python3 -c '
import sqlite3, sys
con = sqlite3.connect("/data/fold.db")
for cid in sys.argv[1:]:
    n = con.execute("DELETE FROM connected_accounts WHERE id = ?", (cid,)).rowcount
    print(f"deleted connected_accounts {cid}: {n}")
con.commit()
' PASTE_CONNECTION_ID
```

**What you should see:** `deleted connected_accounts <id>: 1` for each remaining row removed (`0` if the ID did not match or was already removed with its user in Step 5).

## 7. Clear all browser sessions and both OAuth state tables

Always run this step — rows can remain in these tables even when no sign-in provider is currently configured. **Warning:** clearing `sessions` signs everyone out of the web app.

```bash
docker run --rm --user 999:999 --volumes-from "$(docker compose ps -aq fold)" \
  python:3-alpine python3 -c '
import sqlite3
con = sqlite3.connect("/data/fold.db")
for tbl in ("sessions", "oauth_states", "provider_oauth_states"):
    n = con.execute(f"DELETE FROM {tbl}").rowcount
    print(f"deleted {tbl}: {n}")
con.commit()
'
```

**What you should see:** three lines (`deleted sessions: N`, `deleted oauth_states: N`, `deleted provider_oauth_states: N`).

## 8. Remove any unrecognised LLM or embedding provider by ID (skip if none)

Delete any unrecognised row from `llm_providers` (using `provider_id` from Step 3; on `0.7.0`, this also clears any `projects.llm_provider_id` reference to the deleted provider):

```bash
docker run --rm --user 999:999 --volumes-from "$(docker compose ps -aq fold)" \
  python:3-alpine python3 -c '
import sqlite3, sys
con = sqlite3.connect("/data/fold.db")
con.execute("PRAGMA foreign_keys = ON")
proj_cols = {r[1] for r in con.execute("PRAGMA table_info(projects)")}
for pid in sys.argv[1:]:
    if "llm_provider_id" in proj_cols:
        con.execute("UPDATE projects SET llm_provider_id = NULL WHERE llm_provider_id = ?", (pid,))
    n = con.execute("DELETE FROM llm_providers WHERE id = ?", (pid,)).rowcount
    print(f"deleted llm_providers {pid}: {n}")
con.commit()
' PASTE_LLM_PROVIDER_ID
```

Delete any unrecognised row from `embedding_providers` (using `provider_id` from Step 3):

```bash
docker run --rm --user 999:999 --volumes-from "$(docker compose ps -aq fold)" \
  python:3-alpine python3 -c '
import sqlite3, sys
con = sqlite3.connect("/data/fold.db")
for pid in sys.argv[1:]:
    n = con.execute("DELETE FROM embedding_providers WHERE id = ?", (pid,)).rowcount
    print(f"deleted embedding_providers {pid}: {n}")
con.commit()
' PASTE_EMBEDDING_PROVIDER_ID
```

**What you should see:** `deleted llm_providers <id>: 1` and/or `deleted embedding_providers <id>: 1` (`0` means the ID did not match).

If a provider address was not yours, or its extra headers are not yours, also replace that provider's API key at the provider, since Fold may have been sending it to that address.

## 9. Start Fold and verify it is healthy

Use `docker compose up -d fold` (not `docker compose start` or `restart`, which do not re-read `.env` or `docker-compose.yml`):

```bash
docker compose up -d fold
```

Wait a few seconds, then check health:

```bash
export FOLD_URL="http://localhost:8765"
curl -fsS "$FOLD_URL/health" -w "\n"
```

**What you should see:** `Container ...-fold-1 Recreated` / `Started` (when `.env` or `docker-compose.yml` changed), then `{"status":"healthy","version":"0.7.0","timestamp":"..."}` (or `"0.6.4"` if you have not upgraded yet).

If you generated a new admin key in Step 2, paste it in place of `PASTE_NEW_ADMIN_KEY_HERE` to confirm it works:

```bash
export NEW_ADMIN_API_KEY="PASTE_NEW_ADMIN_KEY_HERE"
curl -fsS -H "Authorization: Bearer $NEW_ADMIN_API_KEY" "$FOLD_URL/auth/me" -w "\n"
```

**What you should see:** JSON for the admin user with `"roles":["admin"]`.

These steps remove access; they do not review projects, groups, members, or memories that a leaked admin key could have added or changed.
