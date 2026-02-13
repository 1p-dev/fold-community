#!/bin/bash
# convert-sessions.sh - Batch convert OpenClaw JSONL sessions to clean markdown
# Usage: convert-sessions.sh [--all | --recent N] [sessions_dir] [output_dir]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
CONVERT_SINGLE="$SCRIPT_DIR/convert-session-single.sh"

MODE="${1:---recent}"
COUNT="${2:-50}"

# Auto-detect sessions directory
if [ -n "${3:-}" ]; then
    SESSIONS_DIR="$3"
elif [ -d "$HOME/.openclaw/agents/main/sessions" ]; then
    SESSIONS_DIR="$HOME/.openclaw/agents/main/sessions"
else
    echo "❌ Sessions directory not found. Pass it as argument: convert-sessions.sh --all 50 /path/to/sessions"
    exit 1
fi

# Auto-detect output directory
find_workspace() {
    local dir="$PWD"
    while [ "$dir" != "/" ]; do
        [ -f "$dir/MEMORY.md" ] && echo "$dir" && return
        dir=$(dirname "$dir")
    done
    echo "${WORKSPACE:-$PWD}"
}

OUTPUT_DIR="${4:-$(find_workspace)/memory/sessions}"
mkdir -p "$OUTPUT_DIR"

get_files() {
    if [ "$MODE" = "--all" ]; then
        find "$SESSIONS_DIR" -name "*.jsonl" -not -name "*deleted*" -not -name "*tmp*" -not -name "*summary*" -not -name "*test*" -not -name "sessions.json" | sort
    else
        find "$SESSIONS_DIR" -name "*.jsonl" -not -name "*deleted*" -not -name "*tmp*" -not -name "*summary*" -not -name "*test*" -not -name "sessions.json" -printf '%T@ %p\n' | sort -rn | head -n "$COUNT" | awk '{print $2}'
    fi
}

CONVERTED=0
SKIPPED=0

while IFS= read -r jsonl_file; do
    [ -z "$jsonl_file" ] && continue

    basename_f=$(basename "$jsonl_file" .jsonl)
    outfile="$OUTPUT_DIR/${basename_f}.md"

    if [ -f "$outfile" ] && [ "$outfile" -nt "$jsonl_file" ]; then
        SKIPPED=$((SKIPPED + 1))
        continue
    fi

    result=$("$CONVERT_SINGLE" "$jsonl_file" "$OUTPUT_DIR" 2>&1 || true)
    if echo "$result" | grep -q "✅"; then
        CONVERTED=$((CONVERTED + 1))
    else
        SKIPPED=$((SKIPPED + 1))
    fi

done < <(get_files)

echo "✅ Converted: $CONVERTED | Skipped: $SKIPPED"
