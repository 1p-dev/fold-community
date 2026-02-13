#!/bin/bash
# remember.sh - Register a memory in short-term.md
# Usage: remember.sh "description" "memory/path/to/file.md"
# The memory file must already exist. This script updates short-term.md.
# Fold watches the filesystem and indexes new files automatically.

set -euo pipefail

# Find workspace root (directory containing MEMORY.md)
find_workspace() {
    local dir="$PWD"
    while [ "$dir" != "/" ]; do
        [ -f "$dir/MEMORY.md" ] && echo "$dir" && return
        dir=$(dirname "$dir")
    done
    echo "${WORKSPACE:-$PWD}"
}

WORKSPACE="${WORKSPACE:-$(find_workspace)}"
SHORT_TERM="$WORKSPACE/memory/short-term.md"
MAX_ITEMS=30

DESCRIPTION="${1:?Usage: remember.sh \"description\" \"memory/path/to/file.md\"}"
FILE_PATH="${2:?Usage: remember.sh \"description\" \"memory/path/to/file.md\"}"
TIMESTAMP=$(date +"%Y-%m-%d %H:%M")

if [ ! -f "$SHORT_TERM" ]; then
    mkdir -p "$(dirname "$SHORT_TERM")"
    echo "# Short-Term Memory" > "$SHORT_TERM"
fi

EXISTING=$(tail -n +2 "$SHORT_TERM" | head -n $((MAX_ITEMS - 1)))

{
    echo "# Short-Term Memory"
    echo "1. [$TIMESTAMP] $DESCRIPTION → [$FILE_PATH]"

    NUM=2
    while IFS= read -r line; do
        [ -z "$line" ] && continue
        CONTENT=$(echo "$line" | sed 's/^[0-9]*\. //')
        echo "$NUM. $CONTENT"
        NUM=$((NUM + 1))
        [ $NUM -gt $MAX_ITEMS ] && break
    done <<< "$EXISTING"
} > "$SHORT_TERM"

echo "✅ Added to short-term.md: $DESCRIPTION"
