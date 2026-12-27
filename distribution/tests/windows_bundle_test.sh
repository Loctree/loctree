#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
TMP_ROOT=$(mktemp -d)
trap 'rm -rf "$TMP_ROOT"' EXIT

workflow="$ROOT_DIR/.github/workflows/release-bundles.yml"
grep -F 'bash_runner_temp="$(cygpath -u "$RUNNER_TEMP")"' "$workflow" >/dev/null
grep -F 'verify_dir="$BASH_RUNNER_TEMP/bundle-verify"' "$workflow" >/dev/null
grep -F 'extract_dir="$BASH_RUNNER_TEMP/version-smoke"' "$workflow" >/dev/null
grep -F 'work="$BASH_RUNNER_TEMP/lsp-asset"' "$workflow" >/dev/null
if grep -E '(verify_dir|extract_dir|work)="\$RUNNER_TEMP/(bundle-verify|version-smoke|lsp-asset)"' "$workflow" >/dev/null; then
  echo "Windows tar paths must use the Git Bash-normalized runner temp" >&2
  exit 1
fi

mkdir -p "$TMP_ROOT/bin" "$TMP_ROOT/release-payload"

# The public staging tree omits the repository-owned Makefile. Run the
# builder against the same isolated make fixture in either checkout.
mkdir -p "$TMP_ROOT/distribution"
touch "$TMP_ROOT/Makefile"
cp "$ROOT_DIR/distribution/build-bundle.sh" "$ROOT_DIR/distribution/check_release_privacy.py" "$TMP_ROOT/distribution/"
builder="$TMP_ROOT/distribution/build-bundle.sh"

cat > "$TMP_ROOT/bin/make" <<'SH'
#!/usr/bin/env bash
set -euo pipefail

repo=""
staging=""
target=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -C) repo="$2"; shift 2 ;;
    STAGING_DIR=*) staging="${1#STAGING_DIR=}"; shift ;;
    TARGET=*) target="${1#TARGET=}"; shift ;;
    *) shift ;;
  esac
done
[[ -n "$repo" && -n "$staging" && -n "$target" ]]
mkdir -p "$staging/bin" "$staging/components"
bins=(loct loctree loctree-mcp loctree-lsp)
component=loctree
suffix=""
if [[ "$target" == *-windows-* ]]; then
  suffix=.exe
fi
for bin in "${bins[@]}"; do
  printf '#!/usr/bin/env bash\nprintf "%s test\\n"\n' "$bin" > "$staging/bin/$bin$suffix"
  chmod +x "$staging/bin/$bin$suffix"
done
printf '{"source":"test","components":[{"name":"%s"}]}\n' "$component" \
  > "$staging/components/$component.json"
SH
chmod +x "$TMP_ROOT/bin/make"

cat > "$TMP_ROOT/bin/curl" <<'SH'
#!/usr/bin/env bash
set -euo pipefail

url=""
output=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -o) output="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
[[ -n "$url" && -n "$output" ]]
cp "$FAKE_RELEASE_DIR/${url##*/}" "$output"
SH
chmod +x "$TMP_ROOT/bin/curl"

archive_name="aicx-v0.12.5-x86_64-pc-windows-msvc-slim.zip"
python3 - "$TMP_ROOT/release-payload/$archive_name" <<'PY'
import sys
import zipfile

with zipfile.ZipFile(sys.argv[1], "w") as archive:
    archive.writestr("aicx-v0.12.5/aicx.exe", "aicx test\n")
    archive.writestr("aicx-v0.12.5/aicx-mcp.exe", "aicx-mcp test\n")
PY
if command -v shasum >/dev/null 2>&1; then
  archive_sha=$(shasum -a 256 "$TMP_ROOT/release-payload/$archive_name" | awk '{print $1}')
else
  archive_sha=$(sha256sum "$TMP_ROOT/release-payload/$archive_name" | awk '{print $1}')
fi
printf '%s  %s\n' "$archive_sha" "$archive_name" \
  > "$TMP_ROOT/release-payload/$archive_name.sha256"

# Model Git Bash checksum behavior without depending on the host platform.
# The production helper must hash stdin; passing a Windows filename directly
# lets GNU checksum tools prefix an otherwise correct digest with `\`.
cat > "$TMP_ROOT/bin/shasum" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
[[ "$#" -eq 2 && "$1" == "-a" && "$2" == "256" ]]
cat >/dev/null
printf '%s  -\n' "$FAKE_ARCHIVE_SHA"
SH
chmod +x "$TMP_ROOT/bin/shasum"

real_tar=$(command -v tar)
cat > "$TMP_ROOT/bin/tar" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
args=("$@")
for ((i = 0; i < ${#args[@]}; i++)); do
  if [[ "${args[$i]}" == "-czf" ]]; then
    archive="${args[$((i + 1))]}"
    [[ "$archive" != */* && "$archive" != *:* ]]
  fi
done
exec "$REAL_TAR" "$@"
SH
chmod +x "$TMP_ROOT/bin/tar"

asset() {
  bash "$builder" 0.14.4 \
    --aicx-version 0.12.5 \
    --no-sync \
    --dry-run \
    --print-aicx-asset "$1"
}

[[ "$(asset aarch64-apple-darwin)" == "aicx-v0.12.5-aarch64-apple-darwin-slim.zip" ]]
[[ "$(asset x86_64-unknown-linux-gnu)" == "aicx-v0.12.5-x86_64-linux-gnu-slim.tar.gz" ]]
[[ "$(asset x86_64-pc-windows-msvc)" == "aicx-v0.12.5-x86_64-pc-windows-msvc-slim.zip" ]]

verify_windows_bundle() {
  local archive="$1"
  local contents_file="$2"
  local root="loctree-0.14.4-x86_64-pc-windows-msvc"
  [[ -s "$archive" ]]
  tar -tzf "$archive" > "$contents_file"
  for bin in loct.exe loctree.exe loctree-mcp.exe loctree-lsp.exe aicx.exe aicx-mcp.exe; do
    grep -Fx "$root/bin/$bin" "$contents_file" >/dev/null
  done
  grep -Fx "$root/CHECKSUMS.sha256" "$contents_file" >/dev/null
  grep -Fx "$root/components.json" "$contents_file" >/dev/null
  grep -Fx "$root/README.md" "$contents_file" >/dev/null
  if grep -Fx "$root/bin/loct" "$contents_file" >/dev/null; then
    echo "Windows bundle contains an unsuffixed loct binary" >&2
    exit 1
  fi
}

FAKE_RELEASE_DIR="$TMP_ROOT/release-payload" \
FAKE_ARCHIVE_SHA="$archive_sha" \
REAL_TAR="$real_tar" \
LOCTREE_GPG_KEY_ID="" \
PATH="$TMP_ROOT/bin:$PATH" bash "$builder" 0.14.4 \
  --aicx-version 0.12.5 \
  --target x86_64-pc-windows-msvc \
  --bundle-flavor full \
  --bundle-suffix "" \
  --dist-dir "$TMP_ROOT/dist" \
  --work-dir "$TMP_ROOT/work" \
  --no-sync

verify_windows_bundle \
  "$TMP_ROOT/dist/loctree-0.14.4-x86_64-pc-windows-msvc.tar.gz" \
  "$TMP_ROOT/contents.txt"

# Verify zip extraction falls back cleanly to python3 when unzip is absent.
mkdir -p "$TMP_ROOT/no-unzip-bin"
for cmd in awk basename bash cat chmod cp cut dirname env find grep gunzip gzip head install mkdir mktemp mv python3 rm sed sh sha256sum sort tail tr uname wc; do
  if resolved=$(command -v "$cmd" 2>/dev/null); then
    printf '#!/bin/sh\nexec "%s" "$@"\n' "$resolved" > "$TMP_ROOT/no-unzip-bin/$cmd"
    chmod +x "$TMP_ROOT/no-unzip-bin/$cmd"
  fi
done
no_unzip_path="$TMP_ROOT/bin:$TMP_ROOT/no-unzip-bin"
if PATH="$no_unzip_path" command -v unzip >/dev/null 2>&1; then
  echo "synthetic PATH must exclude unzip" >&2
  exit 1
fi

FAKE_RELEASE_DIR="$TMP_ROOT/release-payload" \
FAKE_ARCHIVE_SHA="$archive_sha" \
REAL_TAR="$real_tar" \
LOCTREE_GPG_KEY_ID="" \
PATH="$no_unzip_path" bash "$builder" 0.14.4 \
  --aicx-version 0.12.5 \
  --target x86_64-pc-windows-msvc \
  --bundle-flavor full \
  --bundle-suffix "" \
  --dist-dir "$TMP_ROOT/dist-no-unzip" \
  --work-dir "$TMP_ROOT/work-no-unzip" \
  --no-sync

verify_windows_bundle \
  "$TMP_ROOT/dist-no-unzip/loctree-0.14.4-x86_64-pc-windows-msvc.tar.gz" \
  "$TMP_ROOT/contents-no-unzip.txt"

echo "Windows release bundle contract passed"
