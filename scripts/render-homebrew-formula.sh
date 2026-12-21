#!/usr/bin/env bash
# render-homebrew-formula.sh — emit a Prebuilt-First Homebrew formula consuming
# the signed canonical release bundles published on Loctree/loctree-release.
# Never invokes cargo or compiles from source on end-user machines.
set -euo pipefail

FORMULA_NAME=${1:?"formula name required (loct, loctree, loct-mcp, or loct-lsp)"}
VERSION=${2:?"version required (e.g. 0.15.3)"}
OUTPUT_PATH=${3:?"output path required"}

mkdir -p "$(dirname "$OUTPUT_PATH")"

BUNDLE_REPO="${BUNDLE_RELEASE_REPO:-Loctree/loctree-release}"
DARWIN_ARM_ASSET="loctree-${VERSION}-aarch64-apple-darwin.tar.gz"
DARWIN_INTEL_ASSET="loctree-${VERSION}-x86_64-apple-darwin.tar.gz"
LINUX_INTEL_ASSET="loctree-${VERSION}-x86_64-unknown-linux-gnu.tar.gz"

CONFLICTS_SNIPPET=""

case "$FORMULA_NAME" in
  loct)
    CLASS_NAME="Loct"
    DESCRIPTION="Structural code intelligence for AI agents (loct, loctree, loctree-mcp, loctree-lsp)"
    RELEASE_REPO="${BUNDLE_REPO}"
    DARWIN_ARM_SHA="${BUNDLE_DARWIN_AARCH64_SHA:-${CLI_DARWIN_AARCH64_SHA:?BUNDLE_DARWIN_AARCH64_SHA is required}}"
    DARWIN_INTEL_SHA="${BUNDLE_DARWIN_X86_64_SHA:-${CLI_DARWIN_X86_64_SHA:?BUNDLE_DARWIN_X86_64_SHA is required}}"
    LINUX_INTEL_SHA="${BUNDLE_LINUX_X86_64_SHA:-${CLI_LINUX_X86_64_SHA:?BUNDLE_LINUX_X86_64_SHA is required}}"
    CONFLICTS_SNIPPET='  conflicts_with "loctree", because: "both install loct, loctree, loctree-mcp, and loctree-lsp"'
    INSTALL_SNIPPET=$'    root = Dir.exist?("bin") ? Pathname.new("bin") : Pathname.new(".")\n    %w[loct loctree loctree-mcp loctree-lsp].each do |exe|\n      candidate = root/exe\n      bin.install candidate if candidate.exist?\n    end'
    TEST_SNIPPET=$'    assert_match version.to_s, shell_output("#{bin}/loct --version")\n\n    (testpath/"test.js").write("export const answer = 42;\\n")\n    output = shell_output("#{bin}/loct #{testpath}")\n    assert_match "test.js", output'
    ;;
  loctree)
    CLASS_NAME="Loctree"
    DESCRIPTION="Structural code intelligence for AI agents (loct, loctree, loctree-mcp, loctree-lsp)"
    RELEASE_REPO="${BUNDLE_REPO}"
    DARWIN_ARM_SHA="${BUNDLE_DARWIN_AARCH64_SHA:-${CLI_DARWIN_AARCH64_SHA:?BUNDLE_DARWIN_AARCH64_SHA is required}}"
    DARWIN_INTEL_SHA="${BUNDLE_DARWIN_X86_64_SHA:-${CLI_DARWIN_X86_64_SHA:?BUNDLE_DARWIN_X86_64_SHA is required}}"
    LINUX_INTEL_SHA="${BUNDLE_LINUX_X86_64_SHA:-${CLI_LINUX_X86_64_SHA:?BUNDLE_LINUX_X86_64_SHA is required}}"
    CONFLICTS_SNIPPET='  conflicts_with "loct", because: "both install loct, loctree, loctree-mcp, and loctree-lsp"'
    INSTALL_SNIPPET=$'    root = Dir.exist?("bin") ? Pathname.new("bin") : Pathname.new(".")\n    %w[loct loctree loctree-mcp loctree-lsp].each do |exe|\n      candidate = root/exe\n      bin.install candidate if candidate.exist?\n    end'
    TEST_SNIPPET=$'    assert_match version.to_s, shell_output("#{bin}/loct --version")\n\n    (testpath/"test.js").write("export const answer = 42;\\n")\n    output = shell_output("#{bin}/loct #{testpath}")\n    assert_match "test.js", output'
    ;;
  loct-mcp)
    CLASS_NAME="LoctMcp"
    DESCRIPTION="MCP server for Loctree structural code intelligence"
    RELEASE_REPO="${BUNDLE_REPO}"
    DARWIN_ARM_SHA="${BUNDLE_DARWIN_AARCH64_SHA:-${MCP_DARWIN_AARCH64_SHA:?BUNDLE_DARWIN_AARCH64_SHA is required}}"
    DARWIN_INTEL_SHA="${BUNDLE_DARWIN_X86_64_SHA:-${MCP_DARWIN_X86_64_SHA:?BUNDLE_DARWIN_X86_64_SHA is required}}"
    LINUX_INTEL_SHA="${BUNDLE_LINUX_X86_64_SHA:-${MCP_LINUX_X86_64_SHA:?BUNDLE_LINUX_X86_64_SHA is required}}"
    INSTALL_SNIPPET=$'    root = Dir.exist?("bin") ? Pathname.new("bin") : Pathname.new(".")\n    if (root/"loctree-mcp").exist?\n      bin.install (root/"loctree-mcp")\n      bin.install_symlink "loctree-mcp" => "loct-mcp"\n    else\n      bin.install (root/"loct-mcp")\n    end'
    TEST_SNIPPET=$'    assert_match version.to_s, shell_output("#{bin}/loct-mcp --version")\n    assert_match "Usage", shell_output("#{bin}/loct-mcp --help")'
    ;;
  loct-lsp)
    CLASS_NAME="LoctLsp"
    DESCRIPTION="Language server for Loctree structural code intelligence"
    RELEASE_REPO="${BUNDLE_REPO}"
    DARWIN_ARM_SHA="${BUNDLE_DARWIN_AARCH64_SHA:-${LSP_DARWIN_AARCH64_SHA:?BUNDLE_DARWIN_AARCH64_SHA is required}}"
    DARWIN_INTEL_SHA="${BUNDLE_DARWIN_X86_64_SHA:-${LSP_DARWIN_X86_64_SHA:?BUNDLE_DARWIN_X86_64_SHA is required}}"
    LINUX_INTEL_SHA="${BUNDLE_LINUX_X86_64_SHA:-${LSP_LINUX_X86_64_SHA:?BUNDLE_LINUX_X86_64_SHA is required}}"
    INSTALL_SNIPPET=$'    root = Dir.exist?("bin") ? Pathname.new("bin") : Pathname.new(".")\n    if (root/"loctree-lsp").exist?\n      bin.install (root/"loctree-lsp")\n      bin.install_symlink "loctree-lsp" => "loct-lsp"\n    else\n      bin.install (root/"loct-lsp")\n    end'
    TEST_SNIPPET=$'    assert_match version.to_s, shell_output("#{bin}/loct-lsp --version")\n    assert_match "Usage", shell_output("#{bin}/loct-lsp --help")'
    ;;
  *)
    echo "Unknown formula: $FORMULA_NAME" >&2
    exit 1
    ;;
esac

{
  cat <<EOF
class ${CLASS_NAME} < Formula
  desc "${DESCRIPTION}"
  homepage "https://loct.io"
  version "${VERSION}"
  license "BUSL-1.1"
EOF
  if [[ -n "$CONFLICTS_SNIPPET" ]]; then
    printf '\n%s\n' "$CONFLICTS_SNIPPET"
  fi
  cat <<EOF

  on_macos do
    on_arm do
      url "https://github.com/${RELEASE_REPO}/releases/download/v${VERSION}/${DARWIN_ARM_ASSET}"
      sha256 "${DARWIN_ARM_SHA}"
    end

    on_intel do
      url "https://github.com/${RELEASE_REPO}/releases/download/v${VERSION}/${DARWIN_INTEL_ASSET}"
      sha256 "${DARWIN_INTEL_SHA}"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/${RELEASE_REPO}/releases/download/v${VERSION}/${LINUX_INTEL_ASSET}"
      sha256 "${LINUX_INTEL_SHA}"
    end
  end

  def install
${INSTALL_SNIPPET}
  end

  test do
${TEST_SNIPPET}
  end
end
EOF
} > "$OUTPUT_PATH"
