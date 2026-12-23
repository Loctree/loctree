# Changelog

## [Unreleased]

### Added

- A hook suggests structural queries before broad text searches.

### Fixed

- When a search path contains a shell variable or command substitution
  that the hook cannot resolve, strict mode leaves the search alone.
- Hooks stop at the nearest `.git` or `.loctree` boundary so a nested checkout
  cannot use a parent project's snapshot. If there is no local `.loctree`
  directory, the edit and read hooks check `loct snapshot-path --json` for
  a published snapshot. The search hook runs from the same root.

## [0.1.0] - 2026-05-08

### Added

- Initial MCP and language server configuration.
- Nine skills, three review agents and five shell hooks for exploring
  dependencies and assessing changes.
