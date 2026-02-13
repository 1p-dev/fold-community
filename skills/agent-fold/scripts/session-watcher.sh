#!/bin/bash
# session-watcher.sh - Watch for new/modified JSONL sessions and convert to markdown
# Usage: session-watcher.sh [sessions_dir]
# Requires: inotify-tools (apt install inotify-tools)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
CONVERT_SINGLE="$SCRIPT_DIR/convert-session-single.sh"

# Auto-detect sessions directory
if [ -n "${1:-}" ]; then
    SESSIONS_DIR="$1"
elif [ -d "$HOME/.openclaw/agents/main/sessions" ]; then
    SESSIONS_DIR="$HOME/.openclaw/agents/main/sessions"
else
    echo "❌ Sessions directory not found. Pass it as argument."
    exit 1
fi

echo "[session-watcher] Watching $SESSIONS_DIR for changes..."

inotifywait -m -e close_write -e moved_to --format '%f' "$SESSIONS_DIR" | while read -r filename; do
    case "$filename" in
        *.jsonl)
            case "$filename" in
                *deleted*|*tmp*|*summary*|*test*) continue ;;
            esac
            echo "[session-watcher] $(date +%H:%M:%S) Changed: $filename"
            sleep 5
            "$CONVERT_SINGLE" "$SESSIONS_DIR/$filename" 2>&1 || true
            ;;
    esac
done
