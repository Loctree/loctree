# Loctree CLI ↔ MCP Flag Parity Matrix

## Shared Parameters Across Tools

- `project` / `--project` / `--root`: explicit repo path (always pass `project` over MCP).
- `force_no_git` / `--force-non-git`: permit non-git directory scans.

## Tool-by-Tool Flag Mapping

| Tool | MCP parameters | CLI flags |
|---|---|---|
| `context` | `file`, `task`, `scope[]`, `scope_mode` (`all`\|`any`), `changed`, `with_aicx`, `no_aicx`, `aicx_project`, `format` (`json`\|`markdown`), `section`, `fresh`, `no_scan`, `fail_stale` | `--file`, `--task`, `--scope`, `--scope-mode`, `--changed`, `--with-aicx`, `--no-aicx`, `--aicx-project` / `--aicx-bucket`, `--format` / `--markdown` / `--json` / `--full`, `--fresh`, `--no-scan`, `--fail-stale` |
| `slice` | `file`, `consumers`, `no_consumers`, `depth`, `rescan` | `<PATH>`, `--consumers`, `--no-consumers`, `--depth`, `--rescan`, `--include-untracked` |
| `focus` | `directory`, `consumers`, `no_consumers`, `depth`, `rescan` | `<DIR>`, `--consumers`, `--no-consumers`, `--depth`, `--json` |
| `body` | `symbol`, `file`, `line_cap`, `max_chars`, `no_limit`, `rescan` | `<SYMBOL\|F:A-B>`, `--max-lines`, `--max-chars`, `--no-limit`, `--json` |
| `find` | `name`, `mode` (`symbols`\|`discover`\|`literal`\|`regex`\|`where-symbol`\|`who-imports`\|`tagmap`\|`ast`), `query`, `files`, `preset`, `file`, `lang`, `exported_only`, `dead_only`, `similar`, `min_score`, `whole_token`, `no_generated`, `group_by_file`, `count_only`/`slim`, `limit`, `offset`, `with_aicx`, `aicx_project` | `<QUERY...>`, `--literal`, `--discover`, `--regex`, `--where-symbol`, `--who-imports`, `--mode`, `--file`/`--path`, `--lang`, `--exported`, `--dead`, `--similar`, `--whole-token`, `--group-by-file`, `-c`/`--count-only`, `--paths-only`, `--compact`, `--include-untracked`, `--limit`, `--offset`, `--all`, `--with-aicx`, `--aicx-project` |
| `impact` | `file`, `depth` | `<FILE>`, `--depth`, `--include-ignored`, `--json` |
| `diff` | `since`, `to`, `include_artifacts`, `with_aicx`, `aicx_project` | `--since`, `--to`, `--changed-files`, `--problems-only`, `--with-aicx`, `--aicx-project` |
| `tree` | `paths[]`, `path_filter`, `depth`, `loc_threshold`, `files_only`, `top`, `summary`, `show_hidden`, `show_ignored`, `find_artifacts` | `[PATHS...]`, `--files`, `--match`, `--depth`, `--top`, `--summary`, `-a`/`--hidden` |
| `follow` | `scope` (`all`\|`dead`\|`cycles`\|`twins`\|`hotspots`\|`trace`\|`commands`\|`events`\|`pipelines`), `handler`, `class`, `limit`, `offset` | `loct follow <scope>` (`--limit`, `--offset`, `--class`), or `loct dead`, `loct cycles`, `loct twins`, `loct hotspots` |
| `suppressions` | `kinds[]` (`allow`, `dead-code`, `nosemgrep`, `ts-ignore`, `eslint-disable`, `noqa`, `type-ignore`, `unsafe`, …), `include_fixtures` | `loct suppressions [--kind ...] [--include-fixtures] [--json]` |
| `prism` | `task[]` (min 2), `with_aicx`, `no_aicx`, `aicx_project`, `limit` | `loct prism --task A --task B [--aicx-project ...] [--no-aicx] [--json]` |
| `repo-view` | `project`, `force_no_git` | `loct repo-view [PROJECT]` |

## CLI-Only Operational Surfaces (`0.17.0+`)

- **SQLite cache (`snapshots.db`) & onboarding:** `loct cache list|stats|clean|prune --max-size <SIZE> --force` · `loct onboard [--web] [--scope user|project]`
- **Literal scan & graph queries:** `loct occurrences <IDENT>` · `loct query <who-imports|where-symbol|component-of|swift-types> <TARGET>` · `loct tagmap <KW>` (`loct crowd` / `mode="crowd"` removed in `0.17.0` — use `loct twins`)
- **Env drift, findings & doctor:** `loct env-truth` · `loct findings` · `loct health` · `loct audit` · `loct coverage` · `loct doctor --cache --scope` · `loct routes`
- **MCP payload spill:** Over-budget MCP responses spill intact to `<loctree-cache>/checkouts/<hash>/mcp-payloads/*.full.json`.
