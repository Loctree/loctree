# Sourced in a subshell by test and preflight. Do not change the caller's
# PATH or hide the installed tools from non-test stages.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
test_home="$(mktemp -d "${TMPDIR:-/tmp}/loctree-test-home.XXXXXX")"
trap 'rm -R -- "$test_home"' EXIT
export HOME="$test_home"
export XDG_CONFIG_HOME="$HOME/.config" XDG_CACHE_HOME="$HOME/.cache"
unset LOCTREE_CONFIG_DIR
export LOCT_CACHE_DIR="$HOME/cache"
export LOCT_AICX_BINARY="$HOME/aicx" AICX_MCP_BINARY="$HOME/aicx-mcp"
printf '%s\n' '#!/bin/sh' 'exit 1' > "$LOCT_AICX_BINARY"
chmod +x "$LOCT_AICX_BINARY"
ln -s "$LOCT_AICX_BINARY" "$AICX_MCP_BINARY"
