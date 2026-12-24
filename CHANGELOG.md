# Changelog

This project follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Dates refer to source versions. Package availability varies by channel.
See the [release downloads](https://github.com/Loctree/loctree/releases).

## [Unreleased]

## [0.17.4] - 2026-12-24

### Changed

- Release archives for Apple silicon, Linux with glibc and Windows now include
  AICX 0.17.6. The build accepts only the AICX files recorded for this release.
- Release programs no longer contain the directory paths of the machine that
  built them. Every archive is also checked for private text before publication.

### Fixed

- The installer works on a Mac without `gpg`. It checks the SHA-256 checksum
  and the Apple Developer ID signature of every program. When `gpg` is
  installed, the GPG signature is still required.
- The installer supports Macs with an Intel processor.
- On Linux without `gpg`, the installer names the package to install.
- Refuse an initial scan when `--fail-stale` finds no snapshot.
- Keep human `find -c` output to counts, scope and explicitly requested per-file counts.
- Reject unknown `routes --framework` values and list accepted labels.
- Suggest narrowing oversized output without recommending unsupported `--all` flags.
- Include checkout SQLite files once in project cache cleanup estimates and freed bytes, excluding retained atlases.
- Point multi-path CLI slice requests to MCP `slice(files=[...])`.
- Exclude `.backup`, `.bak` and `.orig` files from production-source commit checks.

## [0.17.3] - 2026-12-22

### Fixed

- A path passed to `loct find` now limits results to the requested file or directory.
- `loct find --where-symbol` returns a result for each requested symbol.
- When matching Tauri events in Rust, Loctree reads the event name from
  the second argument of `emit_to` instead of treating the window as the event.

## [0.17.1] - 2026-12-18

### Added

- Define dependency rules in `.loctree/policy.toml` to check architectural
  boundaries with `loct lint`.
- `loct onboard` can install the Loctree skill and configure the MCP server.

## [0.17.0] - 2026-12-16

### Added

- Run `loct onboard` to set up a project from a terminal or local browser.

### Removed

- The `crowd` command was retired. Use `loct twins --subsystems` to compare
  groups of related files.

## [0.16.0] - 2026-12-12

### Changed

- Each checkout stores its analysis in a separate SQLite database.

### Fixed

- `loct context --no-rescan` reports a missing snapshot instead of starting
  a scan.

## [0.15.3] - 2026-12-10

### Added

- `loct find --preset cursor` searches for cursor-related code and checks
  Swift cursor usage.
- Use `--exclude-tests` with `loct find` or `loct occurrences` to limit
  results to files outside the test set.

## [0.15.2] - 2026-11-09

### Security

- Updated the MCP server to use version 3.9.0 of the `rmcp` SDK.

## [0.15.1] - 2026-10-14

### Fixed

- AICX queries now wait for delayed output until the request deadline,
  preventing a successful query from appearing empty.

## [0.15.0] - 2026-10-14

### Fixed

- The VS Code and JetBrains integrations distinguish an unavailable
  repository health score from a score of zero.

## [0.14.5] - 2026-09-20

### Fixed

- Running `loct` through npm no longer displays the deprecation warning
  for the older `loctree` command.

## [0.14.4] - 2026-08-24

### Fixed

- Windows builds of the MCP server now include the command-line parser
  and logging dependencies.

## [0.14.3] - 2026-08-23

### Added

- The bundle builder supports 64-bit Windows executables for the MSVC target.

## [0.14.2] - 2026-08-23

### Added

- MCP clients can use `body` to read a symbol's source and `diff` to
  compare repository changes.
- The npm wrapper includes the `loctree-lsp` command for editors.

## [0.14.1] - 2026-07-24

### Added

- Search for several identifiers at once with `loct find Foo Bar`. A match
  for either term is included.

## [0.14.0] - 2026-07-15

### Added

- `loct anchors --format json` emits stable file and symbol identifiers
  for tools that attach information to source code.

## [0.13.1] - 2026-07-12

### Added

- Literal searches can group matches by file and page through results
  with `--group-by-file`, `--limit` and `--offset`.
- `--whole-token` keeps a hyphenated identifier together when matching
  a search term.

## [0.13.0] - 2026-07-08

### Changed

- Loctree switched to the [Business Source License 1.1](LICENSE).
  Earlier 0.8.x releases retain their original terms.
