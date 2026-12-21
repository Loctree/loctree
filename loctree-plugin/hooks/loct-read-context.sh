#!/usr/bin/env bash
# ============================================================================
# loct-read-context.sh v2 - File context augmentation for Read tool (no impact, slice only)
# ============================================================================
# Purpose:
#   PostToolUse hook for Claude Code that adds loctree context when reading
#   source files. Shows file structure (exports, imports) and impact analysis.
#
# Key goals:
#   - Claude receives file structure via hookSpecificOutput.additionalContext
#   - Does NOT suppress output (user should see file contents)
#   - Only triggers for source files (not configs, READMEs, etc.)
#
# ============================================================================

set -uo pipefail

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH"

# ---------------------------------------------------------------------------
# Dependencies
# ---------------------------------------------------------------------------
command -v loct >/dev/null 2>&1 || exit 0
command -v jq   >/dev/null 2>&1 || exit 0

# ---------------------------------------------------------------------------
# Logging (optional, same location as grep hook)
# ---------------------------------------------------------------------------
LOG_FILE="${LOCT_HOOK_LOG_FILE:-$HOME/.claude/logs/loct-read.log}"
mkdir -p "$(dirname "$LOG_FILE")" 2>/dev/null || true

# Append one line to the hook log; never writes to stdout, which must stay
# valid JSON for Claude Code to parse.
log_line() {
  printf '%s\n' "$*" >>"$LOG_FILE" 2>/dev/null || true
}

# ---------------------------------------------------------------------------
# Read hook input (stdin JSON)
# ---------------------------------------------------------------------------
HOOK_INPUT="$(cat)"
[[ -z "$HOOK_INPUT" ]] && exit 0

# Extract file path
FILE_PATH="$(printf '%s' "$HOOK_INPUT" | jq -j '.tool_input.file_path // empty' 2>/dev/null)"
[[ -z "$FILE_PATH" ]] && exit 0
# Walk absolute shell paths, including native Windows input under Git Bash.
if command -v cygpath >/dev/null 2>&1; then
  FILE_PATH="$(cygpath -u -- "$FILE_PATH" 2>/dev/null)" || exit 0
fi
if [[ "$FILE_PATH" != /* ]]; then
  SESSION_CWD="$(printf '%s' "$HOOK_INPUT" | jq -j '.session_cwd // .cwd // empty' 2>/dev/null)"
  if [[ -n "$SESSION_CWD" ]]; then
    cd -- "$SESSION_CWD" 2>/dev/null || exit 0
  fi
  FILE_PATH="$PWD/$FILE_PATH"
fi
[[ ! -f "$FILE_PATH" ]] && exit 0

# ---------------------------------------------------------------------------
# Filter: only source files
# ---------------------------------------------------------------------------
SOURCE_EXTENSIONS="ts|tsx|js|jsx|rs|py|vue|svelte|go|rb|java|kt|swift|c|cpp|h|hpp"

if ! printf '%s' "$FILE_PATH" | grep -qE "\.($SOURCE_EXTENSIONS)$"; then
  exit 0
fi

# Skip test files, mocks, and generated files
if printf '%s' "$FILE_PATH" | grep -qiE '(\.test\.|\.spec\.|\.mock\.|__tests__|__mocks__|\.generated\.|\.d\.ts$)'; then
  exit 0
fi

# Skip node_modules, dist, build directories
if printf '%s' "$FILE_PATH" | grep -qE '(node_modules|/dist/|/build/|/target/|\.next/)'; then
  exit 0
fi

# ---------------------------------------------------------------------------
# Find the nearest checkout or legacy snapshot directory
# ---------------------------------------------------------------------------
REPO_ROOT="$(dirname "$FILE_PATH")"
# Stop at the nearest repo boundary (.git dir or worktree/submodule file) or snapshot dir,
# whichever comes first: a nested checkout never borrows an outer folder's stray .loctree.
while [[ "$REPO_ROOT" != "/" ]] && [[ ! -d "$REPO_ROOT/.loctree" ]] && [[ ! -e "$REPO_ROOT/.git" ]]; do
  REPO_ROOT="$(dirname "$REPO_ROOT")"
done

if [[ ! -d "$REPO_ROOT/.loctree" ]]; then
  # SQLite snapshots live outside the checkout. Probe only this Git root.
  [[ -e "$REPO_ROOT/.git" ]] || exit 0
  (cd "$REPO_ROOT" && loct snapshot-path --json) 2>/dev/null |
    jq -e '.exists == true' >/dev/null 2>&1 || exit 0
fi

REL_PATH="${FILE_PATH#"$REPO_ROOT"/}"

# One slice injection per canonical file per session. State stays in the
# cache or TMPDIR, never in the worktree.
SESSION_ID="$(printf '%s' "$HOOK_INPUT" | jq -r '.session_id // .sessionId // "session"' 2>/dev/null)"
SESSION_ID="$(printf '%s' "$SESSION_ID" | tr -c 'A-Za-z0-9._-' '_')"
[[ -n "$SESSION_ID" ]] || SESSION_ID="session"
if CANON="$(realpath "$FILE_PATH" 2>/dev/null)"; then
  :
else
  CANON="$FILE_PATH"
fi
STATE_BASE="${LOCT_CACHE_DIR:-}"
case "$STATE_BASE" in
  ""|"$REPO_ROOT"|"$REPO_ROOT"/*) STATE_BASE="${TMPDIR:-/tmp}" ;;
esac
STATE_DIR="${STATE_BASE%/}/loct-read-context/${SESSION_ID}"
if mkdir -p "$STATE_DIR" 2>/dev/null; then
  if command -v shasum >/dev/null 2>&1; then
    FILE_HASH="$(printf '%s' "$CANON" | shasum -a 256 | awk '{print $1}')"
  else
    FILE_HASH="$(printf '%s' "$CANON" | sha256sum | awk '{print $1}')"
  fi
  MARKER="${STATE_DIR}/${FILE_HASH}"
  if [[ -f "$MARKER" ]]; then
    exit 0
  fi
else
  MARKER=""
fi

# Run loct commands in subshell to avoid prompt pollution
run_loct_in_repo() {
  (cd "$REPO_ROOT" && "$@") 2>&1
}

# ---------------------------------------------------------------------------
# Logging
# ---------------------------------------------------------------------------
log_line ""
log_line "==== LOCT READ CONTEXT ===="
log_line "time: $(date '+%Y-%m-%d %H:%M:%S')"
log_line "file: $REL_PATH"
log_line "repo: $(basename "$REPO_ROOT")"
log_line "==========================="

# ---------------------------------------------------------------------------
# Run loct commands
# ---------------------------------------------------------------------------
SLICE_OUTPUT=""

# Get file structure (slice) - deps + consumers summary
# NOTE: impact analysis removed to reduce context bloat.
# The loct-edit-warning hook handles impact checks before edits.
SLICE_OUTPUT="$(run_loct_in_repo loct slice "$REL_PATH")" || true

# Skip if empty
if [[ -z "$SLICE_OUTPUT" ]]; then
  exit 0
fi

# ---------------------------------------------------------------------------
# Format output
# ---------------------------------------------------------------------------
REPO_NAME="$(basename "$REPO_ROOT")"

CONTEXT="LOCTREE FILE CONTEXT
repo: ${REPO_NAME}
file: ${REL_PATH}
"

if [[ -n "$SLICE_OUTPUT" ]]; then
  CONTEXT+="
--- FILE STRUCTURE (slice) ---
${SLICE_OUTPUT}
"
fi

# Cap the injected text at 4 KB. The hint names the command that prints the rest.
MAX_BYTES=4096
HINT="truncated — run loct slice ${REL_PATH}"
CONTEXT_BYTES="$(printf '%s' "$CONTEXT" | wc -c | tr -d ' ')"
if [[ "$CONTEXT_BYTES" -gt "$MAX_BYTES" ]]; then
  HINT_BYTES="$(printf '%s' $'\n'"$HINT" | wc -c | tr -d ' ')"
  KEEP_BYTES=$((MAX_BYTES - HINT_BYTES))
  if [[ "$KEEP_BYTES" -lt 1 ]]; then
    KEEP_BYTES=1
  fi
  CONTEXT="$(printf '%s' "$CONTEXT" | head -c "$KEEP_BYTES")"$'\n'"$HINT"
fi

# ---------------------------------------------------------------------------
# Emit JSON output
# ---------------------------------------------------------------------------
if [[ -n "${MARKER:-}" ]]; then
  : >"$MARKER" 2>/dev/null || true
fi
CTX_JSON="$(printf '%s' "$CONTEXT" | jq -Rs .)"

cat <<EOF
{
  "hookSpecificOutput": {
    "hookEventName": "PostToolUse",
    "additionalContext": $CTX_JSON
  }
}
EOF
