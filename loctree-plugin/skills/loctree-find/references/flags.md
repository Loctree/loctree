# `find` Flags & Modes

## Modes (`mode` in MCP / switches in CLI)

- `literal` (CLI default): Exact identifier-boundary scan (`whole_token=true` treats `-` as token-internal).
- `where-symbol` (`--where-symbol`): Definition and re-export lookup; complete results by default (`limit` opt-in).
- `who-imports` (`--who-imports`): Reverse dependency edges for a file.
- `discover` / `symbols` (MCP default `symbols`, CLI `--discover`): Broad AST, parameter, and fuzzy candidates (`lang`, `exported_only`, `dead_only`, `similar`, `min_score`).
- `regex` (`--regex`): Raw regex over indexed files with scope receipt (`file` scoping supported).
- `tagmap`: Unified keyword cluster (`files + facts + dead`); `loct crowd` and `mode="crowd"` were removed in `0.17.0` (use `loct twins` for duplicate/export-overlap analysis).
- `ast` (MCP): Tree-sitter S-expression `query` over snapshot-relative `files`.

## Rollup, Scope & Output Controls

- `file` / `--file` / `--path`: Path/suffix filter (or regex path filter in CLI `--file`).
- `no_generated`: Exclude generated and minified artifacts.
- `group_by_file` / `--group-by-file`: Attach per-file count rollup.
- `count_only` / `slim` / `-c`: Return totals/counts without occurrence lines.
- `--paths-only` (CLI): Emit unique matching paths with counters.
- `limit` / `offset` / `--all`: CLI `loct find` (literal mode) paginates by default (`limit=50`, emitting `truncated=true` and `page.next_offset` in `--json`; pass `--all` for full results). MCP `find` is unlimited by default unless `limit` is passed.
- `with_aicx` / `aicx_project`: Attach corroborated AICX decision memory (`symbols`/`discover`/`literal`/`regex`).
