# Homebrew distribution

Install the prebuilt suite with `brew install loctree/tap/loct`.
It includes `loct`, `loctree`, `loctree-mcp` and `loctree-lsp`.

If you still use the deprecated Homebrew tap, migrate with
`brew untap loctree/tools && brew install loctree/tap/loct`.

## Release verification

The [tap workflow](../../.github/workflows/homebrew-release.yml) uses the
signed checksums from Loctree/loctree-release for the requested tag.
Follow the [release checklist](../../docs/release/README.md) to verify
the published formulas from fresh taps.
