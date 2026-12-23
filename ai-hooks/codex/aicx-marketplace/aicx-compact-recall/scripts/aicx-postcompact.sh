#!/usr/bin/env bash
# Restore recent conversation context after compaction.
# Codex delivers the digest through SessionStart with matcher compact.
# Keep the latest request near the start of the preview and list transcript
# paths last. Requires jq and standard Unix text processing tools.

set -uo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH"
umask 077

CHUNK_SIZE="${AICX_RECALL_CHUNK_LINES:-400}"
# Set AICX_RECALL_STRIP_SKILLS=0 to keep full skill bodies inline.
STRIP_SKILLS="${AICX_RECALL_STRIP_SKILLS:-1}"
# Set AICX_RECALL_DEDUP=0 to skip logical-turn block dedup.
DEDUP="${AICX_RECALL_DEDUP:-1}"
# Limit each section independently so long responses cannot displace the request.
ASK_LINES="${AICX_RECALL_ASK_LINES:-26}"
STATE_LINES="${AICX_RECALL_STATE_LINES:-30}"
TAIL_LINES="${AICX_RECALL_TAIL_LINES:-18}"
REFS_MAX="${AICX_RECALL_REFS_MAX:-12}"

input=$(cat)
session_id=$(printf '%s' "$input" | jq -r '.session_id // empty' 2>/dev/null || true)
[ -z "$session_id" ] && exit 0
agent="${AICX_HOOK_AGENT:-codex}"

# Report missing or unusable extracts even when compaction can continue.
emit_fallback() {
  printf 'POSTCOMPACT RECALL DEGRADED — %s.\nBefore acting on earlier instructions, read the original conversation transcript and any saved session notes. The summary alone may omit details. Expected extract: %s\n' "$1" "${extract:-<none>}"
}

# Prefer the conversation export and support the older filename as a fallback.
extract="$HOME/.aicx/extracts/${agent}/${session_id}_conversation.md"
[ -f "$extract" ] || extract="$HOME/.aicx/extracts/${agent}/${session_id}.md"
if [ ! -f "$extract" ]; then
  emit_fallback "aicx extract not found at $extract (PreCompact failed or aicx missing)"
  exit 0
fi

# Compaction may append events after extraction. Accept growth, but reject
# a smaller transcript or a different path. Consume the sidecar after recall
# to prevent reuse when the next extraction is missing.
freshness="$extract.freshness.json"
if [ ! -f "$freshness" ]; then
  emit_fallback "freshness sidecar missing for $extract (PreCompact did not seal this extract)"
  exit 0
fi
sealed_path=$(jq -r '.transcript_path // empty' "$freshness" 2>/dev/null || true)
sealed_bytes=$(jq -r '.raw_bytes // empty' "$freshness" 2>/dev/null || true)
hook_path=$(printf '%s' "$input" | jq -r '.transcript_path // .transcriptPath // empty' 2>/dev/null || true)
if [ -n "$hook_path" ] && [ -n "$sealed_path" ] && [ "$hook_path" != "$sealed_path" ]; then
  emit_fallback "extract freshness path mismatch: sealed=$sealed_path live=$hook_path"
  exit 0
fi
transcript_path="${hook_path:-$sealed_path}"
if [ -n "$transcript_path" ] && [ -f "$transcript_path" ] && [ -n "$sealed_bytes" ]; then
  raw_bytes=$(wc -c <"$transcript_path" | tr -d ' ')
  case "$raw_bytes$sealed_bytes" in
    *[!0-9]*)
      emit_fallback "extract freshness unreadable sizes: sealed=$sealed_bytes live=$raw_bytes"
      exit 0
      ;;
  esac
  if [ "$raw_bytes" -lt "$sealed_bytes" ]; then
    emit_fallback "extract freshness shrink: sealed raw_bytes=$sealed_bytes live=$raw_bytes (transcript replaced/truncated)"
    exit 0
  fi
fi

raw_lines=$(wc -l <"$extract" | tr -d ' ')
[ "$raw_lines" -lt 1 ] && { emit_fallback "extract at $extract is empty"; exit 0; }

chunk_dir="/tmp/aicx-recall/${agent}/${session_id}"
mkdir -p "$chunk_dir"
# Clear stale chunks from a prior compact in the same session
find "$chunk_dir" -maxdepth 1 -name 'chunk-*' -type f -delete 2>/dev/null || true
processed="${chunk_dir}/.processed.md"
rm -f "$processed"

# ── Stage 1: strip skill/private bodies ─────────────────────────────────
# Pattern recognized in aicx extracts:
#   <blockquote>\n\n````\nBase directory for this skill: /path/to/<name>\n
#   ...skill body...\n````\n\n</blockquote>
# Keep the skill name in the chronology and omit the fenced body.
if [ "$STRIP_SKILLS" = "1" ]; then
  awk '
    /^\*\*\[[0-9][0-9:]*\] (assistant[[:space:]_-]+)?(analysis|reasoning|thinking|internal_thought):\*\*[[:space:]]*$/ {
      in_private = 1
      next
    }
    in_private && /^\*\*\[[0-9][0-9:]*\] (user|assistant):\*\*[[:space:]]*$/ {
      in_private = 0
    }
    in_private { next }
    /^<thinking([[:space:]>]|$)/ { in_thinking = 1; next }
    in_thinking && /<\/thinking>/ { in_thinking = 0; next }
    in_thinking { next }
    /^Base directory for this skill: / {
      n = split($0, parts, "/")
      skill_name = parts[n]
      print "[SKILL BODY STRIPPED: " skill_name "]"
      in_skill = 1
      next
    }
    in_skill && /^````[[:space:]]*$/ {
      in_skill = 0
      next
    }
    !in_skill { print }
  ' "$extract" >"${processed}.s1"
else
  cp "$extract" "${processed}.s1"
fi

# ── Stage 2: logical-turn block dedup ───────────────────────────────────
# A repeated turn can span many lines. Keep the first occurrence of each
# complete block and omit placeholder references when choosing recent turns.
if [ "$DEDUP" = "1" ]; then
  awk '
    function flush( key) {
      if (block == "") return
      if (block ~ /<dedup-ref:[^>]+>/ || block ~ /&lt;dedup-ref:[^&]+&gt;/) {
        block = ""
        return
      }
      key = block
      if (!(key in seen)) {
        printf "%s", block
        seen[key] = 1
      }
      block = ""
    }
    /^\*\*\[[0-9][0-9:]*\] (user|assistant):\*\*[[:space:]]*$/ {
      flush()
      block = $0 ORS
      in_turn = 1
      next
    }
    {
      if (in_turn) block = block $0 ORS
      else print
    }
    END { flush() }
  ' "${processed}.s1" >"$processed"
else
  mv "${processed}.s1" "$processed"
fi
rm -f "${processed}.s1"

processed_lines=$(wc -l <"$processed" | tr -d ' ')
reduction_pct=$((100 - (processed_lines * 100 / raw_lines)))

# Save the processed transcript in chunks for optional inspection.
split -l "$CHUNK_SIZE" -d -a 3 "$processed" "${chunk_dir}/chunk-" 2>/dev/null || true
num_chunks=$(find "$chunk_dir" -maxdepth 1 -name 'chunk-*' -type f | wc -l | tr -d ' ')
[ "$num_chunks" -lt 1 ] && { emit_fallback "chunking produced no chunks from $extract"; exit 0; }
last_idx=$((num_chunks - 1))
last_chunk=$(printf 'chunk-%03d' "$last_idx")

# ── Digest extraction ───────────────────────────────────────────────────────
# Split the processed transcript into turns and keep the LAST of each role.
# Turn headers look like: **[HH:MM:SS] user:**  /  **[HH:MM:SS] assistant:**
# close()+truncating-redirect makes each role file hold ONLY its most-recent turn.
last_user="${chunk_dir}/.last_user"
last_asst="${chunk_dir}/.last_asst"
rm -f "$last_user" "$last_asst"
awk -v uf="$last_user" -v af="$last_asst" '
  function flush() {
    if (role=="u")      { close(uf); printf "%s", buf > uf }
    else if (role=="a") { close(af); printf "%s", buf > af }
  }
  /^\*\*\[[0-9][0-9:]*\] user:\*\*[[:space:]]*$/      { flush(); role="u"; buf=""; next }
  /^\*\*\[[0-9][0-9:]*\] assistant:\*\*[[:space:]]*$/ { flush(); role="a"; buf=""; next }
  { if (role!="") buf = buf $0 "\n" }
  END { flush() }
' "$processed" 2>/dev/null || true

# Render a captured turn: strip the markdown quote prefix, squeeze blank runs,
# cap to N lines, and footnote the remainder. Reads from a FILE (never echo).
render_turn() {
  local src="$1" max="$2" total
  [ -s "$src" ] || return 1
  total=$(sed -e 's/^>[[:space:]]\{0,1\}//' "$src" | grep -cve '^[[:space:]]*$')
  [ "${total:-0}" -lt 1 ] && return 1
  sed -e 's/^>[[:space:]]\{0,1\}//' "$src" | cat -s | grep -ve '^[[:space:]]*$' | head -n "$max"
  if [ "$total" -gt "$max" ]; then
    printf '   …[+%s more lines — full text in the transcript/chunks below]\n' "$((total - max))"
  fi
  return 0
}

# Include recent paths and revisions as navigation hints.
refs=$(
  tail -n 200 "$processed" \
    | grep -oE '(/[A-Za-z0-9._-]+){2,}\.[A-Za-z0-9]+(:[0-9]+)?|[A-Za-z0-9_-]+(/[A-Za-z0-9_.-]+)+\.(py|rs|sh|kdl|md|swift|toml|js|ts|json|tsx|kt)(:[0-9]+)?' \
    | sed "s|$HOME|~|g" \
    | grep -vE '^~?/?(tmp|private|var|usr|opt|bin|etc)/' \
    | sort -u | head -n "$REFS_MAX"
)
# Short hex strings are candidate revisions. Verify them against Git.
shas=$(tail -n 200 "$processed" | grep -oiE 'commit[^0-9a-f]{0,4}[0-9a-f]{7,12}|\b[0-9a-f]{7}\b' \
  | grep -oE '[0-9a-f]{7,12}' | sort -u | head -n 6)

# Show a short preview of each recent turn in chronological order.
breadcrumb=$(
  awk '
    /^\*\*\[[0-9][0-9:]*\] (user|assistant):\*\*[[:space:]]*$/ {
      if (hdr != "") print hdr " — " first
      hdr = $0; sub(/^\*\*/, "", hdr); sub(/:\*\*[[:space:]]*$/, "", hdr)
      first = ""; want = 1; next
    }
    want && $0 !~ /^[[:space:]]*$/ {
      line = $0; gsub(/^>[[:space:]]*/, "", line)
      if (line != "") { first = substr(line, 1, 110); want = 0 }
    }
    END { if (hdr != "") print hdr " — " first }
  ' "$processed" | tail -n 8
)

# Put the latest request before the transcript paths.
build_digest() {
  printf 'AICX RECALL — session %s\n' "$session_id"
  printf 'Read the recovered turns before resuming work. Check the transcript for details missing from the summary.\n'

  printf '\n▓▓▓ [P0] LATEST ASK — latest user request ▓▓▓\n'
  render_turn "$last_user" "$ASK_LINES" \
    || printf '   (no user turn parsed — see the transcript below)\n'

  printf '\n▓▓▓ STATE — latest assistant response (check decisions, changes and next steps) ▓▓▓\n'
  render_turn "$last_asst" "$STATE_LINES" \
    || printf '   (no assistant turn parsed — see the transcript below)\n'

  if [ -n "$refs" ] || [ -n "$shas" ]; then
    printf '\n▓▓▓ FILES & REFS touched recently ▓▓▓\n'
    [ -n "$shas" ] && printf '   commits: %s\n' "$(printf '%s ' "$shas" | tr '\n' ' ')"
    [ -n "$refs" ] && printf '%s\n' "$refs" | sed 's/^/   /'
  fi

  printf '\n▓▓▓ RECENT TURNS — chronological breadcrumb (newest last) ▓▓▓\n'
  if [ -n "$breadcrumb" ]; then
    printf '%s\n' "$breadcrumb" | sed 's/^/   /'
  else
    tail -n "$TAIL_LINES" "$processed"
  fi

  printf '\n▓▓▓ APPENDIX (transcript and chunks) ▓▓▓\n'
  printf '   %s chunks (skill-stripped + block-deduped, %s%% smaller), chronological:\n' "$num_chunks" "$reduction_pct"
  printf '     %s/chunk-000 (oldest) … %s/%s (newest)\n' "$chunk_dir" "$chunk_dir" "$last_chunk"
  printf '   Full raw transcript: %s\n' "$extract"
  printf '   Skills show as [SKILL BODY STRIPPED: <name>] — re-open via the Skill tool.\n'
}

# Readability pass: un-escape the HTML entities the markdown extract carries (&quot; &lt; &gt; &#39;
# &amp;) and drop aicx's own per-turn footer line so it never leaks into the digest sections.
clean() {
  sed -e 's/&quot;/"/g' -e 's/&#39;/'"'"'/g' -e 's/&lt;/</g' -e 's/&gt;/>/g' -e 's/&amp;/\&/g' \
    -e '/Generated by ai-contexters/d'
}

# Remove invalid UTF-8 and C0 controls except tab and newline.
# Use the fallback if the resulting digest is empty.
recall_text=$(build_digest 2>/dev/null | clean | LC_ALL=C tr -d '\000-\010\013-\037' | iconv -f UTF-8 -t UTF-8 -c)
if [ -n "$recall_text" ]; then
  printf '%s\n' "$recall_text"
  # One-shot seal: next compact must run PreCompact again or recall degrades.
  if [ -f "$freshness" ]; then
    mv -f "$freshness" "${freshness}.consumed" 2>/dev/null || rm -f "$freshness"
  fi
else
  emit_fallback "recall digest assembly failed (sanitize error or empty processed transcript)"
fi
