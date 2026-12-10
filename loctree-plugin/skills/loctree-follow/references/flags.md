# `follow` Parameters & Companion CLI Commands

## MCP `follow` Parameters

- `scope`: `"dead"`, `"cycles"`, `"twins"`, `"hotspots"`, `"trace"`, `"commands"`, `"events"`, `"pipelines"`, or `"all"` (default).
- `handler`: Required when `scope="trace"`.
- `class`: Twin class filter (`EXACT`, `SHAPE_SIMILAR`, `NAME_COLLISION`, `IDIOM`, or aliases `structural`, `naming`).
- `limit` / `offset`: Optional pagination controls (`limit` defaults to unlimited across every scope).

## Dedicated CLI Counterparts & Follow-Up Surfaces

- `loct twins [--class ...] [--dead-only] [--include-tests] [--limit N --offset M]`
- `loct dead [--confidence high] [--with-tests] [--with-shadows] [--top N | --all]`
- `loct cycles [--path PAT] [--json]`
- `loct hotspots [--min N] [--leaves] [--limit N]`
- `loct env-truth [--all] [--fail-on KIND] [--json]` (full orphan lists by default)
- `loct suppressions [--kind ...] [--include-fixtures]` / MCP `suppressions`
- `loct diff --since HEAD~1` / MCP `diff`
- `loct body <Symbol|F:A-B>` / MCP `body`
