# Component Sync Manifest

- Component: `engine`
- Version: `0.17.3`
- Target repo: `Loctree/loctree`
- Source commit: `4fd1066cbc1e`
- Generated at: `2026-12-21T22:13:55Z`
- Push mode: `disabled`
- Profile: `public-core`
- Review branch: `codex/clean-0.17.3`
- Dependency mode: `local workspace snapshot`

## Included Payload

- `loctree-rs` -> `loctree-rs`
- `loctree-ast` -> `loctree-ast`
- `loctree-mcp` -> `loctree-mcp`
- `loctree-lsp` -> `loctree-lsp`
- `reports` -> `reports`
- `editors` -> `editors`
- `loctree-plugin` -> `loctree-plugin`
- `distribution/npm` -> `distribution/npm`
- `distribution/macos` -> `distribution/macos`

## Paths Removed From The Mirror

- `.github/workflows/release-bundles.yml`

## Dependency Note

The engine repo carries the full source workspace - loctree, loctree-ast, loctree-mcp, loctree-lsp and the report-leptos renderer - as path dependencies. It builds standalone, with no wait on crates.io publication.
