#!/bin/bash
# recall.sh - Search memories via Fold semantic search
# Usage: recall.sh "query" [limit]
# Config: ~/.config/fold/env (FOLD_URL, FOLD_TOKEN, FOLD_PROJECT_ID)

set -euo pipefail

if [ -z "${FOLD_TOKEN:-}" ] && [ -f "$HOME/.config/fold/env" ]; then
    source "$HOME/.config/fold/env"
fi

FOLD_URL="${FOLD_URL:?Set FOLD_URL or create ~/.config/fold/env}"
FOLD_TOKEN="${FOLD_TOKEN:?Set FOLD_TOKEN or create ~/.config/fold/env}"
FOLD_PROJECT_ID="${FOLD_PROJECT_ID:?Set FOLD_PROJECT_ID or create ~/.config/fold/env}"

QUERY="${1:?Usage: recall.sh \"query\" [limit]}"
LIMIT="${2:-5}"

curl -s -X POST "$FOLD_URL/projects/$FOLD_PROJECT_ID/search" \
  -H "Authorization: Bearer $FOLD_TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"query\": $(echo "$QUERY" | jq -Rs .), \"limit\": $LIMIT}" | \
  jq -r '.results[] | "## \(.title // "Untitled") (score: \(.score | . * 100 | round / 100))\nSource: \(.metadata.source // "unknown") | File: \(.metadata.file_path // "n/a")\n\(.content)\n"'
