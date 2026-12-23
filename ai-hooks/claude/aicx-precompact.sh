#!/usr/bin/env bash
# Save the conversation before compaction for use by aicx-postcompact.sh.
# Requires jq and the aicx CLI. Extraction failures do not block compaction.

set -uo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH"
umask 077

# Bail if aicx not available — never block compaction
command -v aicx >/dev/null 2>&1 || exit 0

input=$(cat)
session_id=$(printf '%s' "$input" | jq -r '.session_id // empty' 2>/dev/null || true)
[ -z "$session_id" ] && exit 0

agent="${AICX_HOOK_AGENT:-claude}"
transcript_path=$(printf '%s' "$input" | jq -r '.transcript_path // .transcriptPath // empty' 2>/dev/null || true)
extract_dir="$HOME/.aicx/extracts/$agent"
extract="$extract_dir/${session_id}_conversation.md"
tmp_extract="$extract.tmp.$$"
mkdir -p "$extract_dir" "$HOME/.aicx/state"

# Use the supplied transcript path to avoid searching the session store.
# Fall back to the session-id filename when older harnesses omit transcript_path.
if [ "$agent" = "codex" ]; then
  if [ -z "$transcript_path" ] || [ ! -f "$transcript_path" ]; then
    transcript_path=$(find "$HOME/.codex/sessions" -type f -name "*-${session_id}.jsonl" -print -quit 2>/dev/null || true)
  fi
  if [ -n "$transcript_path" ] && [ -f "$transcript_path" ]; then
    # aicx >=0.11: agent as subcommand; fallback via --agent (deprecated
    # alias on >=0.11.1, native grammar on <=0.10). --format is gone for good.
    if aicx extract codex "$transcript_path" --conversation -o "$tmp_extract" \
      >/dev/null 2>"$HOME/.aicx/state/precompact-${agent}-${session_id}.log" \
      || aicx extract --agent codex "$transcript_path" --conversation -o "$tmp_extract" \
      >/dev/null 2>>"$HOME/.aicx/state/precompact-${agent}-${session_id}.log"; then
      mv -f "$tmp_extract" "$extract"
      rm -f "$HOME/.aicx/state/precompact-${agent}-${session_id}.log"
    else
      rm -f "$tmp_extract"
    fi
  else
    printf 'Codex transcript not found for session %s\n' "$session_id" \
      >"$HOME/.aicx/state/precompact-${agent}-${session_id}.log"
  fi
else
  # Preserve Claude's established session-store extraction behavior.
  # aicx >=0.11: agent as subcommand; fallback to <=0.10 flag grammar.
  aicx extract "$agent" --session "$session_id" --conversation \
    >/dev/null 2>"$HOME/.aicx/state/precompact-${agent}-${session_id}.log" \
    || aicx extract --agent "$agent" --session "$session_id" --conversation \
    >/dev/null 2>>"$HOME/.aicx/state/precompact-${agent}-${session_id}.log" || true
fi

exit 0
