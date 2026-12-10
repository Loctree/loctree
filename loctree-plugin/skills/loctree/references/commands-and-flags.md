# Loctree Commands & Lossless Defaults Reference

## Lossless vs Opt-In Bounds (`0.15.1+`)

By default, Loctree returns the complete result set without silent default truncation:

- `loct context` — emits full markdown pill sections and full target/test/memory lists; opt-in caps via `LOCT_CONTEXT_LIKELY_TESTS_LIMIT` and `LOCT_CONTEXT_MEMORY_LIMIT`.
- `loct body <SYMBOL|FILE:START-END>` / MCP `body` — emits complete source by default; opt-in caps via `--max-lines N` / `line_cap` and `--max-chars N`. Lines `>= 1 MiB` require `--max-chars` or `--no-limit`.
- `loct find <QUERY>` / MCP `find` — `where-symbol`, `find --file`, `literal`, `regex`, `tagmap`, `crowd`, and `symbols`/`discover` return full results unless `--limit` / `limit` is explicitly set.
- `loct query where-symbol <SYMBOL>` — all definitions by default; pass `--limit N` to cap.
- `loct crowd [PATTERN]` — lossless export-overlap clustering, unlimited crowds by default unless `--limit N` is passed; Swift & private test files excluded by default (`--include-tests` to include).
- `loct env-truth` — full `orphan_reads` and `orphan_decl_names` lists by default.
- `loct twins` / `loct follow` / MCP `follow` — all eligible findings unless `--limit N` / `limit` is set; paged `twins` reports omitted dead parrots honestly when `--limit` truncates the page.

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
