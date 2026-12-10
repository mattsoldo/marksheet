#!/usr/bin/env sh
# Claude Code PostToolUse hook: automatically validates `.ms` workbooks after
# Write/Edit tool calls and surfaces any MSxxxx diagnostics or failed assertions.
set -eu

if ! command -v marksheet >/dev/null 2>&1; then
  exit 0
fi

payload=$(cat)
file_path=$(printf '%s' "$payload" | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(0)
inp = data.get("tool_input") or {}
path = inp.get("file_path") or inp.get("path") or ""
if isinstance(path, str):
    print(path)
' 2>/dev/null || true)

case "$file_path" in
  *.ms) ;;
  *) exit 0 ;;
esac

if [ ! -f "$file_path" ]; then
  exit 0
fi

if ! output=$(marksheet test "$file_path" 2>&1); then
  printf 'Marksheet validation failed for %s:\n%s\n' "$file_path" "$output" >&2
  exit 2
fi
