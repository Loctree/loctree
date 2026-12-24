#!/usr/bin/env bash
set -euo pipefail

# Run a release build command with local directories mapped to neutral names, so
# compiled binaries carry no home, checkout, toolchain or temporary path.
#
# Usage: distribution/with-release-path-maps.sh <target-triple> <command> [args...]

if [[ $# -lt 2 ]]; then
  echo "Usage: $0 <target-triple> <command> [args...]" >&2
  exit 2
fi
TARGET="$1"
shift

ROOT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
if [[ "$TARGET_DIR" != /* && "$TARGET_DIR" != ?:* ]]; then
  TARGET_DIR="$ROOT_DIR/$TARGET_DIR"
fi
SYSROOT=$(rustc --print sysroot)
SEPARATOR=$'\037'

# Cargo reads flags from exactly one source, and CARGO_ENCODED_RUSTFLAGS wins.
# Start from the flags that would otherwise apply. The encoded form also keeps
# paths with spaces intact.
flags=""
if [[ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]]; then
  flags="$CARGO_ENCODED_RUSTFLAGS"
elif [[ -n "${RUSTFLAGS:-}" ]]; then
  read -r -a words <<< "$RUSTFLAGS"
  for word in "${words[@]}"; do
    flags="${flags:+$flags$SEPARATOR}$word"
  done
elif [[ "$TARGET" == *-linux-musl ]]; then
  # Same flags as [target.x86_64-unknown-linux-musl] in .cargo/config.toml,
  # which Cargo ignores once CARGO_ENCODED_RUSTFLAGS is set.
  for word in -C target-feature=+crt-static -C link-self-contained=yes; do
    flags="${flags:+$flags$SEPARATOR}$word"
  done
fi

add_rust_map() {
  flags="${flags:+$flags$SEPARATOR}--remap-path-prefix=$1=$2"
}

add_c_map() {
  local flag="-ffile-prefix-map=$1=$2"
  if [[ "$flag" == *" "* ]]; then
    export CC_SHELL_ESCAPED_FLAGS=1
    flag="\"$flag\""
  fi
  export CFLAGS="${CFLAGS:+$CFLAGS }$flag"
  export CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }$flag"
}

add_map() {
  local source_dir="${1%/}"
  local name="$2"
  if [[ "$TARGET" != *-windows-msvc ]]; then
    add_rust_map "$source_dir" "$name"
    add_c_map "$source_dir" "$name"
  elif command -v cygpath >/dev/null 2>&1; then
    # Cargo and build scripts emit both native and forward-slash paths.
    add_rust_map "$(cygpath -w "$source_dir")" "$name"
    add_rust_map "$(cygpath -m "$source_dir")" "$name"
  else
    add_rust_map "$source_dir" "$name"
  fi
}

# MSVC has no supported option that maps source paths, and C dependencies record
# theirs in assertions. Build them from a directory that names no user.
if [[ "$TARGET" == *-windows-msvc ]] && command -v cygpath >/dev/null 2>&1; then
  export CARGO_HOME='C:\cargo'
fi

# The last matching prefix wins, so the more specific directories come last.
add_map "$HOME" /builder
add_map "${TMPDIR:-/tmp}" /tmp
add_map "$ROOT_DIR" /source
add_map "${CARGO_HOME:-$HOME/.cargo}" /cargo
add_map "$SYSROOT" /rust
add_map "$TARGET_DIR" /build

export CARGO_ENCODED_RUSTFLAGS="$flags"
exec "$@"
