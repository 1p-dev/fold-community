# Git hooks

Install once per clone (applies to every linked worktree too):

```sh
sh scripts/install-git-hooks.sh
```

The `pre-commit` hook runs `scripts/identity-scan.mjs --staged --public-only` against `.identity-scan.json` and, when present on the machine, Fold's own untracked private rules file (`$IDENTITY_SCAN_RULES`, `.local/identity-scan-rules.json`, or `~/.config/fold/identity-scan-rules.json`, passed explicitly via `--rules`).

Run a full public-tree audit manually at any time:

```sh
node scripts/identity-scan.mjs --all --public-only
# Or with an explicit private rules file:
node scripts/identity-scan.mjs --all --public-only --rules ~/.config/fold/identity-scan-rules.json
```
