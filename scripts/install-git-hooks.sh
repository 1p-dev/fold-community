#!/bin/sh
# Point this clone at the tracked hooks in scripts/git-hooks.
# Run once per clone:  sh scripts/install-git-hooks.sh
set -e

ROOT="$(git rev-parse --show-toplevel)"

# Relative path in shared .git/config so hooks resolve from any subdirectory or worktree.
git -C "$ROOT" config core.hooksPath scripts/git-hooks

chmod +x "$ROOT/scripts/git-hooks/pre-commit" "$ROOT/scripts/identity-scan.mjs" 2>/dev/null || true

echo "Installed git hooks."
echo "  core.hooksPath -> scripts/git-hooks (relative to each working tree)"
echo "Try it:  node scripts/identity-scan.mjs --help"
echo "Audit:   node scripts/identity-scan.mjs --all --public-only"
