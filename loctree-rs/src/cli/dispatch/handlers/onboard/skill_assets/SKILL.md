---
name: loctree
description: Structural and literal repository perception before edits, deletes, refactors, or unfamiliar-code work. Use context/repo-view/focus/slice/body/impact/find/diff/follow/suppressions/prism to map scope, dependencies, blast radius, exact occurrences, and analyzer coverage before acting.
argument-hint: "[task, file, directory, or symbol]"
allowed-tools:
  - Read
  - Grep
  - Glob
  - Bash
  - mcp__loctree-mcp__context
  - mcp__loctree-mcp__repo-view
  - mcp__loctree-mcp__slice
  - mcp__loctree-mcp__body
  - mcp__loctree-mcp__impact
  - mcp__loctree-mcp__find
  - mcp__loctree-mcp__diff
  - mcp__loctree-mcp__focus
  - mcp__loctree-mcp__follow
  - mcp__loctree-mcp__suppressions
  - mcp__loctree-mcp__tree
  - mcp__loctree-mcp__prism
---

# Loctree: map before the cut

Loctree turns a repository into a DB-first SQLite dependency graph (`snapshots.db` in the global cache, managed via `loct cache list|stats|prune`), a findings ledger, and an indexed literal truth surface. It answers questions plain text cannot: what a file imports, who consumes it, where an identifier is defined or re-exported, which runtime bridge connects layers, and what scope the answer covers.

It is evidence, not an oracle. Snapshot scope, analyzer coverage, generated code, manifests, reflection, and dynamic loading bound what static graphs see. Pair Loctree with direct reads, tests, manifests, and runtime probes for destructive or user-visible changes.

## Route by question (12 MCP tools ↔ `loct` CLI)

| Question | MCP tool | CLI command |
|---|---|---|
| Full repo/task Context Atlas (`00..05` cards + AICX) | `context(project, scope?, scope_mode?, task?, format?, section?)` | `loct context --task "..." [--scope ... --scope-mode all\|any]` |
| Compact repository overview | `repo-view(project)` | `loct repo-view` |
| Directory physical layout + LOC | `tree(project, paths?, path_filter?, depth?, loc_threshold?, files_only?)` | `loct tree [--files --match 'pat']` |
| Directory coupling & exports | `focus(project, directory, depth?, no_consumers?, rescan?)` | `loct focus <dir> [--depth N] [--no-consumers]` |
| File deps + consumers | `slice(project, file, depth?, no_consumers?, rescan?)` | `loct slice <file> [--depth N] [--no-consumers] [--rescan]` |
| Symbol / range source body | `body(project, symbol, file?, line_cap?, max_chars?, no_limit?, rescan?)` | `loct body <Symbol\|F:A-B> [--max-lines N] [--max-chars N]` |
| Exact literal occurrences | `find(project, name, mode="literal", file?, whole_token?, no_generated?, group_by_file?, count_only?, limit?, offset?)` | `loct find <Ident>` (default `--literal`) |
| Definition / re-export sites | `find(project, name, mode="where-symbol", file?, limit?)` | `loct find <Ident> --where-symbol` / `loct query where-symbol <Ident>` |
| Who imports this file? | `find(project, name, mode="who-imports")` | `loct query who-imports <file>` |
| Domain cluster / raw regex / broad AST discovery | `find(project, name?, mode="tagmap"\|"regex"\|"discover"\|"ast", query?, lang?, exported_only?, similar?)` | `loct tagmap <kw>` / `loct find --regex` / `loct find --discover <Terms>` |
| Rename / delete blast radius | `impact(project, file, depth?)` | `loct impact <file> [--depth N]` |
| Dead / cycles / twins / hotspots / IPC traces | `follow(project, scope, handler?, class?, limit?, offset?)` | `loct follow <scope>` / `loct twins` / `loct dead` |
| Structural delta vs Git ref | `diff(project, since, to?, include_artifacts?, with_aicx?, aicx_project?)` | `loct diff --since <REF> [--with-aicx]` |
| Source-side silencer inventory (literal) | `suppressions(project, kinds?, include_fixtures?)` | `loct suppressions [--kind ...] [--json]` |
| Compare task descriptions and their evidence (score 0–15) | `prism(project, task=["a", "b"], aicx_project?)` | `loct prism --task "a" --task "b"` |

CLI-only surfaces: `loct cache list|stats|prune`, `loct onboard`, `loct env-truth`, `loct findings`, `loct audit`, `loct coverage`, `loct doctor`, `loct routes`, `loct hotspots`, `loct occurrences`, `loct query`, `loct tagmap`.

## Mode, pagination & spill contracts (`0.17.0+`)

- Plain `loct find QUERY` is exact identifier-boundary search; `--literal` is an explicit alias. `--discover` opts into broad AST/parameter/regex/fuzzy candidates, which are never literal proof.
- Over MCP, `find` defaults to `mode="symbols"` for wire parity — pass `mode="literal"` for exact identifier truth, or `mode="ast"` with a tree-sitter S-expression `query`.
- CLI `loct find` (literal mode) paginates by default (`limit=50`, emitting `truncated=true` and `page.next_offset` in `--json`); pass `--all` for full results, `--limit N --offset M` to page, or `-c` / `--paths-only` for compact rollups.
- `context`, `body`, `env-truth`, `query where-symbol`, `focus`, `impact`, `follow`, and MCP `find` emit complete sets by default; caps (`--limit`, `--max-lines`, `--max-chars`, `LOCT_CONTEXT_LIKELY_TESTS_LIMIT`, `LOCT_CONTEXT_MEMORY_LIMIT`) are strictly opt-in.
- Large MCP responses spill intact to `<loctree-cache>/checkouts/<hash>/mcp-payloads/*.full.json` (e.g. `~/Library/Caches/loctree/checkouts/...` on macOS) rather than dropping data; `context(format="markdown")` paginates on whole `## ` sections via `next_section`.
- Legacy `loct crowd` and MCP `mode="crowd"` were removed in `0.17.0` — use `loct twins` for duplicate/export-overlap analysis or `loct tagmap` for keyword clusters.

## Working sequence

1. Confirm repo root, branch/HEAD, dirty state, snapshot scope, and freshness.
2. Run `context` for broad tasks, or `repo-view` → `focus` / `slice` / `find` when bounded.
3. Before editing a file, inspect `slice`. Before deleting or renaming, run `impact` and verify manifests, runtime entrypoints, generated wiring, and tests.
4. Before creating a symbol, run literal `find` + `where-symbol`, then read definitions with `body`.
5. Read exact source and run real project gates before claiming.

## Honest boundaries

- A zero-consumer or dead-code result is a candidate, never deletion permission.
- `impact` covers represented edges in the snapshot graph; `follow trace` covers Tauri/IPC bridges; `routes` covers Python FastAPI/Flask and narrow Rust Axum.
- Empty structural/runtime cards require a freshness/coverage check (`--fresh` / `rescan` / `loct doctor`).
- AICX memory is historical intent, not current code truth.

See [commands-and-flags.md](references/commands-and-flags.md) and [mcp-parity.md](references/mcp-parity.md) for full flag matrices and anti-pipe recipes. Report bugs, missing features, slow/misleading output, or fallback cases at `https://github.com/Loctree/loctree/issues` with `loct --version`, OS/install method, the exact CLI/MCP call, a minimal reproducer, expected vs actual output, and snapshot scope/coverage (redacting secrets and private code).
