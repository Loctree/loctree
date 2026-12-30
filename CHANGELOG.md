# Changelog

This project follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Dates refer to source versions. Package availability varies by channel.
See the [release downloads](https://github.com/Loctree/loctree/releases).

## [Unreleased]

## [0.17.9] - 2026-12-30

### Fixed

- Incremental scans update imports, re-exports, Cargo targets and test status
  when their dependencies change, including across worktrees.
- Python indexes stay current when cache folders and other unrelated entries
  appear. Worktrees can share analyses when neither inherits a configuration.
- Scoped searches name skipped repositories even when only one file was
  searched or the selected directory contains no indexed files.
- Cache cleanup ages leftovers from older indexes and marks an index invalid
  before removing its journals and database.
- The editor keeps its diagnostics while a scan is pending and refreshes them
  when the new index is ready.
- Rust analysis handles Unicode character escapes with long underscore runs.
- MCP limits concurrent snapshot loads and scans. Resident current graphs and
  known small projects bypass the limit. Checkout lock waits and tool
  responses leave those slots free.
- Questions already waiting for a checkout can share one scan across CLI,
  MCP and LSP, including when files change during the scan. Each recipient
  gets the warning. A later question checks the current index or joins a
  later scan.
- Shared scans require matching settings. A request using `--fresh` can
  share a full scan and cannot reuse an incremental reply.
- The language server follows a recreated index after cache cleanup and uses
  current graphs for hover, diagnostics and code actions. Requests naming an
  unknown project return an error.
- Added, restored, removed and renamed files invalidate the saved graph,
  including untracked files that the scanner includes. This also works in
  non-Git directories.
- An edit to a tracked source file excluded by `.loctignore` no longer makes
  every query scan again or marks a complete zero as untrustworthy.
- One request waits at most 60 seconds for snapshot acquisition and reports
  the lock holder on timeout. A saved index remains readable from a read-only
  cache.
- The first scan of each project after upgrading rebuilds its index once.
- Restart servers from earlier versions after upgrading. The versions share
  a checkout lock file, and earlier servers can time out during a longer scan.
- Literal and regex searches distinguish intentional exclusions from read and
  UTF-8 decoding failures. A complete zero reports the scanned scope and
  known omissions, including nested repositories. An empty search cannot
  establish absence. A zero with a read failure returns a nonzero CLI status.
- Loctree versions keep separate checkout indexes per analysis generation.
  Cache cleaning removes retired indexes before current indexes. Automatic
  cleaning keeps retired indexes that are in use, were used in the past seven
  days, or have no reliable last-use timestamp. Age-limited cleanup checks the
  last use of an index of another version in both preview and execution.
- Cleanup preserves shared data with live references, removes unfinished
  unreferenced objects, and removes SQLite journals before their databases.
  Context Atlas cleanup skips linked atlas and run directories.
- Scans use analysis results from Loctree's own cache.
- Context notes are read only from Loctree's own cache.
- Context Atlas manifests record the analysis generation and program version.
  Card readers require compatible manifests, and `cache clean --all` removes
  outdated generated cards from the cache.
- The language server rebuilds incompatible indexes on startup. JetBrains and
  VS Code open cached reports through the language server and identify when
  the server or report needs a version update.
- `loct doctor` distinguishes indexes from another version from damaged indexes.
- Cache cleaning can reclaim idle server indexes. Forced size-limited cleaning
  removes available indexes even when active work or retained data prevents
  meeting the limit and reports the verified remaining byte count.
- CLI `--no-rescan` and MCP `no_scan` label readable snapshots from a different
  analysis generation as stale and identify earlier and later generations.
- `LOCT_CACHE_DIR` must be an absolute path outside the scanned checkout,
  without `..` components. CLI diagnostics and the VS Code extension report
  the refused setting.
- Rust analysis excludes comment text and reports source lines for imports,
  signatures and other facts below comments, blank lines and attributes.
  Escaped character and byte literals preserve the boundaries of surrounding
  Rust code.
- Automatic cache retention uses the user configuration. A project-level
  `[cache]` section prompts a notice once per project and section change.
- Scans leave `.gitignore` unchanged. The CLI reports lock timeouts in plain
  language.

## [0.17.8] - 2026-12-29

### Security

- Updated the bundled SQLite bindings (`rusqlite` 0.44, `libsqlite3-sys` 0.41),
  which resolves RUSTSEC-2026-0459. Existing indexes keep working and are not
  rebuilt.
- The prebuilt packages still include AICX 0.17.7, which carries the older
  SQLite. This update covers the Loctree programs only.

## [0.17.7] - 2026-12-27

### Fixed

- In 0.17.5 and 0.17.6, `loct cache clean --max-size` could remove every current
  index and leave the unused `snapshot.db` files of earlier versions in place.
  Indexes removed this way are rebuilt by the next scan.
- Cache cleaning removes retired `snapshot.db` files and their SQLite sidecars
  before current indexes. With `--max-size`, it then keeps the newest current
  indexes that fit. A single large or unreadable index no longer costs the rest.
  If busy retired stores or preserved files put the limit out of reach, cleaning
  keeps current indexes and explains when to retry or raise the limit. Both
  preview and cleanup protect shared analysis rows still used by older stores.
- Cleaning no longer locks every checkout while measuring the cache. It skips
  busy or changed entries, reports incomplete cleanup with a nonzero exit code,
  and checks for newly referenced analysis data before removing shared rows.
  A process waiting on cleanup now identifies the reason for the wait.
- Cleaning no longer follows symbolic links inside the cache to files elsewhere.

## [0.17.6] - 2026-12-27

### Fixed

- `loct context --with-aicx`, the MCP `context` tool with `with_aicx` and the
  language server now find matching AICX entries even when you start them
  outside the repository. They use the Git remote to identify the project
  and fall back to the folder name when the remote has no owner.
- You can now tell whether AICX found no entries, could not identify the
  project, found several matching projects or was unavailable.

### Changed

- Loctree queries AICX through MCP first, then the CLI.
  `LOCT_AICX_MODE=inprocess` now works like `auto`.
- Since 0.17.0, `loct lint` no longer accepts `--deep`, `--ts`, `--react` or
  `--memory`. Use oxlint and Clippy for general linting.

### Removed

- The `aicx-inprocess` Cargo feature and the dependency on the `aicx` crate.

## [0.17.5] - 2026-12-27

### Added

- MCP `find` accepts `full=true` for the detailed 0.17.4 fields. For a plain
  list of all literal or regex hits, use `locations_only=true` without paging.
- MCP `impact` accepts `compact=true` to omit the dependency chains while
  retaining the direct and transitive file lists and removal assessment.

### Changed

- Release archives for Apple silicon, Linux with glibc and Windows include
  AICX 0.17.7.
- Loctree and older tools such as AICX 0.17.7 can share the same cache
  directory. Loctree builds its own index once and leaves the older database
  in place. Switching between tools no longer forces a full scan.
- Search previews and location lists say when all text was searched and
  report how many binary files were skipped. Unread text still makes an
  answer incomplete.

- `loct env-truth` compares dotenv declarations with code and reports key
  names, locations, set or empty status, precedence and drift. Version 0.17.4
  exposed part of a value hash in JSON and with `--all --hashes`. JSON now
  leaves `value_hash` empty and the legacy flag says the hash is withheld.

- Several MCP clients can read the same project at once. They share the saved
  index and take turns building it when needed.
- All twelve MCP tools advertise a read-only hint. Reading an older index
  leaves the project directory unchanged.
- MCP `find` accepts `query` as an alias for `name` outside AST mode.
  `locations_only=true` reports totals and skipped files, then shows each
  matching line once. A suffix such as `x2` counts matches on that line.
- MCP `find` previews show the total, completeness and up to 20 source rows,
  including when filtered by file, language or limit. A cut page gives the
  next offset. Skipped inputs can make a result incomplete even when all
  known matches fit. Check `skipped` for counts and `full=true` for details.
- Exact symbol definitions come first, with their body when short.
- Each MCP tool description opens with when to use it instead of a text search.
- `loct context` and the MCP `context` tool always suggest five commands that
  you can run as they are. When the project has not been scanned yet, the first
  one is `loct scan`.
- `loct tree --files --json` emits one JSON array of path strings, including
  for zero or one file. Paths are relative for a single root and absolute for
  multiple roots. Previously the output mixed plain paths with an empty array.
- `loct tree --files` with several roots prints full paths, and each tree
  heading names its root in full. Directories with the same name can now be
  told apart.
- When a query has to scan the project first, Loctree says so once on standard
  error. Standard output contains only the answer. `--quiet` hides the message.

### Fixed

- Tauri commands with `rename = "..."` are found again under their new name.
  `loct commands` reported them as missing. `rename_all` changes only argument
  names, as in Tauri, and no longer the command name.
- Configuration and policy errors give a location and reason without
  printing the offending line. The suppressions report skips links that
  lead outside the project.
- `loct env-truth` skips the rest of a broken YAML stream and continues
  with other files. Lines inside a multiline value no longer appear as
  variable names.

- Literal and regular expression searches include Git-tracked files in hidden
  directories. Incomplete answers name skipped files and explain why.
- Source files tracked by Git stay indexed even inside ignored directories.
  When search looks for additional text outside the index, it respects Git
  ignore rules even for committed files.
- Search and source views skip private environment files, SSH files,
  credential stores, key backups and Terraform state and variable files,
  even when committed. Files ending in `.key` are always private.
  Dotenv examples, samples and templates remain searchable, as do
  `.environment.ts`, `.envoy.yaml`, `.env.d.ts` and `config.env.ts`.
- `impact` follows import aliases such as `~/` defined in a nested
  `tsconfig.json`, so it can find callers inside a subproject.
- `loct context` quotes paths that contain spaces or shell characters, so the
  suggested commands work when pasted into a shell.
- `loct tree` accepts a symbolic link to a directory as a root.
- A snapshot left by an older version is moved to the cache even when the cache
  is on another disk. The old file stays in place.
- When one npm platform package is slow to appear in the registry, the others
  are no longer left unpublished.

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
