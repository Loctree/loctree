# Loctree Commands, Pagination & Defaults Reference

## Pagination & Lossless Defaults (`0.17.0+`)

Silent default truncation has been removed across analyzers and MCP handlers; where CLI paging applies, truncation and cursors are explicit:

- `loct context` — emits full markdown pill sections and full target/test/memory lists; opt-in caps via `LOCT_CONTEXT_LIKELY_TESTS_LIMIT` and `LOCT_CONTEXT_MEMORY_LIMIT`. MCP `context` supports `format="markdown"` + `section` cursor for whole-section delivery.
- `loct body <SYMBOL|FILE:START-END>` / MCP `body` — emits complete source by default; opt-in caps via `--max-lines N` / `line_cap` and `--max-chars N`. Lines `>= 1 MiB` require `--max-chars` or `--no-limit`.
- `loct find <QUERY>` (CLI literal mode) — paginates by default (`limit=50`, emitting `truncated: true` and `page.next_offset` in `--json`); pass `--all` for full results, `--limit N --offset M` to page, or `-c` / `--paths-only` for compact rollups.
- MCP `find` — emits complete result sets by default (`where-symbol`, `who-imports`, `literal`, `regex`, `tagmap`, `ast`, and `symbols`/`discover`) unless `limit` is explicitly set, and spills oversized payloads intact to `<loctree-cache>/checkouts/<hash>/mcp-payloads/*.full.json`.
- `loct query where-symbol <SYMBOL>` — all definitions by default; pass `--limit N` to cap.
- `loct tagmap <KW>` — domain keyword cluster search (`files + facts + dead`); `loct crowd` and MCP `mode="crowd"` were removed in `0.17.0` (replaced by `loct twins`).
- `loct env-truth` — full `orphan_reads` and `orphan_decl_names` lists by default.
- `loct twins` / `loct follow` / MCP `follow` — all eligible findings unless `--limit N` / `limit` is set; paged `twins` reports omitted dead parrots honestly when `--limit` truncates the page.
- `loct cache list|stats|clean|prune` — manage the DB-first SQLite dependency graph store (`snapshots.db` in global cache).
- `loct onboard [--web] [--scope user|project]` — interactive setup and client onboarding.

## Anti-Pipe Literal Recipes

- Exact count: `loct find PAT --file F -c` (`--count-only`) or MCP `find(name=PAT, file=F, mode="literal", count_only=true)`
- File list only: `loct find PAT --paths-only`
- Per-file occurrence rollup: `loct occurrences PAT --group-by-file` or MCP `find(..., group_by_file=true)`
- Line slice without `sed`: `loct body F:A-B`
- Raw regex over indexed files: `loct find 'A|B' --regex --file path/glob` or MCP `find(name="A|B", mode="regex")`
- Multi-literal OR (no regex needed): `loct find 'SymA|SymB'` or `loct find SymA SymB`
- Include `.loctignore` files ephemerally: pass `--include-ignored`

## Snapshot Freshness & Health

- `--fresh` — force a fresh scan
- `--no-scan` — query existing snapshot only; error if missing
- `--fail-stale` — refuse stale/incompatible snapshots instead of scanning
- `--force-non-git` / MCP `force_no_git=true` — allow non-git roots

## Issue Reporting (Public Users)

Report stale/noisy/unsupported analyzer outputs at `https://github.com/Loctree/loctree/issues` with `loct --version`, OS, install method, exact CLI/MCP call, minimal reproducer, and snapshot coverage receipt (scrub private data).
