#!/bin/bash
# convert-session-single.sh - Convert a single OpenClaw JSONL session to clean markdown
# Usage: convert-session-single.sh /path/to/session.jsonl [output_dir]

set -euo pipefail

jsonl_file="${1:?Usage: convert-session-single.sh /path/to/session.jsonl [output_dir]}"
[ ! -f "$jsonl_file" ] && echo "File not found: $jsonl_file" && exit 1

# Default output: memory/sessions/ relative to workspace
find_workspace() {
    local dir="$PWD"
    while [ "$dir" != "/" ]; do
        [ -f "$dir/MEMORY.md" ] && echo "$dir" && return
        dir=$(dirname "$dir")
    done
    echo "${WORKSPACE:-$PWD}"
}

OUTPUT_DIR="${2:-$(find_workspace)/memory/sessions}"
mkdir -p "$OUTPUT_DIR"

basename=$(basename "$jsonl_file" .jsonl)
outfile="$OUTPUT_DIR/${basename}.md"

session_date=$(head -1 "$jsonl_file" | jq -r '.timestamp // empty' 2>/dev/null | cut -dT -f1)
session_time=$(head -1 "$jsonl_file" | jq -r '.timestamp // empty' 2>/dev/null | cut -dT -f2 | cut -d. -f1)
[ -z "$session_date" ] && session_date="unknown"
[ -z "$session_time" ] && session_time="unknown"

content=$(jq -r '
    select(.type == "message") |
    select(.message.role == "user" or .message.role == "assistant") |
    ([ .message.content[]? | select(.type == "text") | .text | gsub("^\\s+|\\s+$"; "") | select(length > 0) ] | join("\n")) as $text |
    select($text | length > 0) |
    select(($text | test("^System: \\[.*\\] Exec completed")) | not) |
    select(($text | test("HEARTBEAT_OK|heartbeat poll")) | not) |
    select($text != "NO_REPLY") |
    select(
        (.message.role == "user") or
        ((.message.role == "assistant") and ($text | length > 30))
    ) |
    "### " + (.message.role | ascii_upcase) + " (" + (.timestamp // "?" | split("T")[1] // "?" | split(".")[0] // "?") + ")\n" + $text + "\n"
' "$jsonl_file" 2>/dev/null || true)

msg_count=$(echo "$content" | grep -c "^### " 2>/dev/null || true)

if [ "$msg_count" -lt 3 ]; then
    [ -f "$outfile" ] && rm "$outfile"
    echo "[convert] Skipped $basename (< 3 meaningful messages)"
    exit 0
fi

{
    echo "# Session: ${session_date} ${session_time}"
    echo ""
    echo "- **ID:** ${basename}"
    echo "- **Messages:** ${msg_count}"
    echo ""
    echo "## Conversation"
    echo ""
    echo "$content"
} > "$outfile"

echo "[convert] ✅ $basename ($msg_count messages)"
