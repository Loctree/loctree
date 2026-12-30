# Loctree option reference

Check the [command reference](commands.md) for positional arguments and examples.
Look up options by command below. The same short flag can mean different things.
For example, `-c` counts matches in `find`, includes consumers in `slice` and
selects compact output in a quoted filter.

## Shared options

Use `loct COMMAND [OPTIONS]`. The command determines which output formats,
scan controls and analysis settings apply. Replace uppercase words with values.
Brackets indicate optional values.

| Option | Effect |
| --- | --- |
| `--help`, `-h` | Read general help or the selected command's help. |
| `--help-full` | List commands and aliases, with usage notes. |
| `--help-legacy` | Display migration guidance for older invocations. |
| `--version`, `-V` | Print the build identity. |
| `--json` | Request structured output on commands with a JSON format. The fields depend on the command. |
| `--quiet`, `-q` | Reduce nonessential messages. |
| `--verbose`, `-v` | Include progress and supporting detail. |
| `--color MODE` | Choose `auto`, `always` or `never` for terminal colors. |
| `--fresh` | Require a full scan before answering. A matching full scan can serve requests that were already waiting. Incompatible with read-only controls. |
| `--no-scan` | Prevent an automatic scan. Missing or stale data can cause an error. Check the command's behavior below. |
| `--no-rescan` | Require an existing readable snapshot and warn when serving stale data, including an older analysis generation. |
| `--fail-stale` | Refuse stale or incompatible snapshot data. |
| `--include-ignored` | Include files excluded by `.loctignore` for a temporary read, for example with `find`, `slice` or `impact`. Git ignore rules still apply. |
| `--force-non-git`, `--force-non-git-repository-snapshot` | Allow a scan outside a Git checkout. The filesystem root is still excluded. |
| `--library-mode` | Adjust unused-code heuristics for library projects. |
| `--python-library` | Treat Python `__all__` entries as public API and skip special double-underscore methods. |
| `--py-root DIR` | Add a Python package root for import resolution. Repeat for additional directories. |

For a failing CI check, choose the rule for the relevant command. For example,
`loct lint --fail --sarif` emits SARIF and returns a nonzero status on error
findings. `loct env-truth --fail-on any` instead checks environment warnings.

## Environment settings

Automatic retention uses `[cache]` from the user configuration. The project
configuration can still control analysis settings.

| Variable | Effect |
| --- | --- |
| `LOCT_CACHE_DIR` | Override the default user cache directory with an absolute path outside the scanned checkout. The path may not contain `..` components. Use the same setting for scans and subsequent queries. |
| `LOCT_OPEN_BROWSER` | Set to `0`, `false` or `no` to suppress automatic browser opening for reports. |
| `LOCT_CONTEXT_LIKELY_TESTS_LIMIT` | Limit the likely-tests section of context output. |
| `LOCT_CONTEXT_MEMORY_LIMIT` | Limit the history section of context output. |

## Compatibility

Use `loct findings` instead of `loct --findings`, `loct findings --summary`
instead of `loct --summary` and `loct watch` instead of `loct --watch`.
For the older `--for-ai` bundle, use `loct agent`. Use `loct context --json`
when the consumer expects a context pack.

## Index

| Area | Topics |
| --- | --- |
| Scan and inspect | [auto](#auto) · [scan](#scan) · [watch](#watch) · [repo-view](#repo-view) · [tree](#tree) · [info](#info) · [manifests](#manifests) · [inventory](#inventory) · [atlas](#atlas) · [anchors](#anchors) |
| Search and read source | [find](#find) · [occurrences](#occurrences) · [query](#query) · [body](#body) · [tagmap](#tagmap) |
| Dependencies and changes | [slice](#slice) · [focus](#focus) · [impact](#impact) · [hotspots](#hotspots) · [history](#history) · [diff](#diff) · [plan](#plan) |
| Context and reports | [context](#context) · [agent](#agent) · [prism](#prism) · [insights](#insights) · [report](#report) |
| Findings and policy | [findings](#findings) · [health](#health) · [audit](#audit) · [follow](#follow) · [dead](#dead) · [cycles](#cycles) · [twins](#twins) · [coverage](#coverage) · [lint](#lint) · [suppress](#suppress) · [suppressions](#suppressions) |
| Runtime connections | [trace](#trace) · [commands](#commands) · [events](#events) · [pipelines](#pipelines) · [routes](#routes) · [env-truth](#env-truth) · [dist](#dist) · [layoutmap](#layoutmap) |
| Cache and configuration | [snapshot-path](#snapshot-path) · [snapshot](#snapshot) · [doctor](#doctor) · [cache](#cache) · [prune-old-artifacts](#prune-old-artifacts) · [onboard](#onboard) |
| Help and data access | [help](#help) · [filters](#filters) |

## Scan and inspect

### auto

[Usage and example](commands.md#auto)

| Option | Effect |
| --- | --- |
| `--full-scan` | Rebuild the analysis from source. |
| `--scan-all` | Include hidden and ignored files in the scan. |
| `--no-duplicates` | Hide the duplicate export section. |
| `--no-dynamic-imports` | Hide the dynamic import section. |
| `--agent-json`, `--for-agent-feed` | Deprecated output modes. Prefer `loct agent` for the bundle or `loct context --json` for a context pack. |

### scan

[Usage and example](commands.md#scan)

| Option | Effect |
| --- | --- |
| `--full-scan` | Rebuild the snapshot from source. |
| `--scan-all` | Include hidden and ignored files. |
| `--watch` | Keep scanning for changes. Only one watcher can own a project root at a time. |
| `--replace` | With `--watch`, terminate the current watcher and take over. |
| `--wait[=SECONDS]` | With `--watch`, wait for the lock. Omit the timeout to wait indefinitely. |

### watch

[Usage and example](commands.md#watch)

| Option | Effect |
| --- | --- |
| `--dev` | Run in the foreground. This is the default. |
| `--bg` | Detach and log to `.loctree/watch.log`. |
| `--lsp` | Also run the language server until the watcher exits. |
| `--http` | Also serve MCP at `127.0.0.1:5174/mcp`. |
| `--report` | Serve a local HTML report at `127.0.0.1:5075` and refresh it on snapshot saves. |
| `--port N` | Override the port for HTTP or report mode. |
| `--full-scan` | Rebuild the initial snapshot. |
| `--scan-all` | Include hidden and ignored files. |
| `--replace` | Terminate the existing watcher and take over its lock. |
| `--wait[=SECONDS]` | Wait for the lock, indefinitely if no timeout is supplied. |

### repo-view

[Usage and example](commands.md#repo-view)

Accepts the optional project directory and applicable [shared options](#shared-options).

### tree

[Usage and example](commands.md#tree)

| Option | Effect |
| --- | --- |
| `--depth N`, `-L N` | Limit directory depth. The default is unlimited. |
| `--summary [N]` | Summarize the largest items. Defaults to five when enabled. |
| `--top [N]` | Show only the largest items. Defaults to 50 when enabled. |
| `--loc N`, `--min-loc N` | Highlight items with at least N lines. Smaller items remain in the tree. |
| `--show-hidden`, `-H` | Include hidden entries. |
| `--show-ignored` | Include Git-ignored entries. |
| `--find-artifacts` | Highlight generated files and build artifacts. |
| `--files` | Print one matching path per line. |
| `--match REGEX`, `--path REGEX` | Filter paths by regular expression. |
| `--root DIR` | Set a directory to traverse. |

### info

[Usage and example](commands.md#info)

| Option | Effect |
| --- | --- |
| `--fresh` | Rebuild first. Incompatible with `--no-scan` or `--fail-stale`. |
| `--no-scan`, `--fail-stale` | Refuse missing, stale, corrupt or incompatible snapshots without writing a replacement. |
| `--include-ignored` | Inspect a temporary scan that includes files excluded by `.loctignore`. |

### manifests

[Usage and example](commands.md#manifests)

| Option | Effect |
| --- | --- |
| `--roots DIRS` | Use comma-separated root directories. |

### inventory

[Usage and example](commands.md#inventory)

| Option | Effect |
| --- | --- |
| `--jsonl` | Stream JSON Lines, the default. |
| `--receipt-only` | Print the coverage record alone. |
| `--no-receipt` | Stream files without the opening coverage record. |
| `--include-tests` | Include test files, normally excluded. |
| `--include-generated` | Include generated files, normally excluded. |
| `--units-only` | Restrict results to production code units. |
| `--prefix PATH` | Keep paths starting with this prefix. |
| `--project PATH` | Choose a project root. |

### atlas

[Usage and example](commands.md#atlas)

| Option | Effect |
| --- | --- |
| `--out DIR` | Choose the destination. Defaults to `.loctree/repo-atlas` in the project. |
| `--project PATH` | Choose a project root. |
| `--json` | Print a machine-readable summary of the pointers. |

### anchors

[Usage and example](commands.md#anchors)

| Option | Effect |
| --- | --- |
| `--format json` | Select the JSON representation. |

## Search and read source

### find

[Usage and example](commands.md#find)

| Option | Effect |
| --- | --- |
| `--literal` | Use identifier boundaries, the default. |
| `--regex` | Match a regular expression against raw source text. |
| `--discover` | Search symbols, parameters and related names. |
| `--mode NAME` | Select `literal`, `regex`, `where-symbol`, `who-imports`, `dead`, `exported` or `discover`. |
| `--preset cursor` | Add cursor-related search terms and a Swift check. The query becomes optional. |
| `--or` | Combine multiple discovery terms as alternatives. |
| `--where-symbol` | Locate definitions of the given symbol. |
| `--who-imports` | Find direct importers of the given file. |
| `--symbol PATTERN`, `-s PATTERN`, `--pattern PATTERN` | Search symbol names using a regular expression. |
| `--similar SYMBOL` | Find similar symbol names. |
| `--impact FILE` | Select file impact analysis. Prefer `loct impact FILE` for a dependency walk. |
| `--dead` | Restrict symbol discovery to unused symbols. |
| `--exported` | Restrict symbol discovery to exports. |
| `--lang LANG` | Filter discovery by language, for example `rs`, `ts`, `js` or `py`. |
| `--file PATTERN`, `-f PATTERN`, `--path PATTERN` | Scope literal or regex search by indexed path or suffix. Discovery interprets the pattern as a file regex. |
| `--root PATH`, `--project PATH` | Choose the project root. |
| `--whole-token` | Treat hyphens as part of a literal token. |
| `--exclude-tests` | Exclude test hits. |
| `--no-generated` | Skip generated and minified content during source search. |
| `--include-untracked` | Read untracked sources in memory for literal or regex queries. |
| `--group-by-file` | Include a per-file summary for literal results. |
| `--compact` | Show terse path and line references for literal results. |
| `--count-only`, `-c`, `--slim` | Count occurrences, including multiple matches on one line. Incompatible with `--paths-only`. |
| `--paths-only` | List each matching path once, retaining coverage and counts. |
| `--limit N` | Cap the current page or section. With `--paths-only`, count files. |
| `--offset N` | Start a literal page at zero-based offset N. |
| `--all` | Return all literal or definition results. |
| `--with-aicx` | Include related AICX history. |
| `--aicx-project ID` | Choose the history project, for example `owner/repo`. |

### occurrences

[Usage and example](commands.md#occurrences)

| Option | Effect |
| --- | --- |
| `--root PATH`, `--project PATH` | Set the project root. |
| `--regex` | Use a regular expression for the search. |
| `--whole-token` | Treat hyphens as token characters. |
| `--exclude-tests` | Exclude tests. |
| `--no-generated` | Skip generated and minified content. |
| `--include-untracked` | Include untracked sources in memory. |
| `--group-by-file` | Include counts grouped by file. |
| `--count-only`, `-c`, `--slim` | Return occurrence counts without the matches. Incompatible with `--paths-only`. |
| `--paths-only` | Return unique file paths, coverage and counts. |
| `--compact` | Show a path, line number and short context. |
| `--limit N` | Cap the page by occurrence or, with `--paths-only`, by file. |
| `--offset N` | Start at zero-based offset N. |
| `--all` | Clear an explicit result limit. |
| `--json` | Emit structured locations and context. |

### query

[Usage and example](commands.md#query)

| Option | Effect |
| --- | --- |
| `--limit N` | Cap definition results. The default returns all matches. |
| `--all` | Explicitly request all matches. Incompatible with `--limit`. |
| `--root PATH`, `--project PATH` | Select the project root. |
| `--json` | Return structured matches. |

### body

[Usage and example](commands.md#body)

| Option | Effect |
| --- | --- |
| `--file PATH` | Disambiguate a symbol by file. Omit this flag for line ranges. |
| `--root PATH`, `--project PATH` | Set the project root. |
| `--max-lines N`, `--line-cap N` | Limit source lines per result. |
| `--max-chars N` | Limit Unicode characters per result. |
| `--no-limit` | Allow very long lines, including lines of at least 1 MiB. An explicit line cap still applies. |
| `--json` | Include source, file, line range and truncation metadata. |

### tagmap

[Usage and example](commands.md#tagmap)

| Option | Effect |
| --- | --- |
| `--include-tests` | Include test files. |
| `--limit N` | Cap the number of items in each section. |
| `--all` | Clear an earlier section limit. |
| `--json` | Return counts and items for each section. |

## Dependencies and changes

### slice

[Usage and example](commands.md#slice)

| Option | Effect |
| --- | --- |
| `--consumers`, `-c` | Include reverse dependencies, the default. |
| `--no-consumers` | Show dependencies alone. |
| `--include-locals` | Include local symbols alongside exports. |
| `--depth N` | Limit dependency traversal depth. |
| `--root PATH`, `--project PATH` | Set the root for resolving imports. |
| `--rescan` | Update the snapshot before looking up the file. |
| `--include-untracked` | Read an untracked target in memory without a full rescan. |

### focus

[Usage and example](commands.md#focus)

| Option | Effect |
| --- | --- |
| `--consumers`, `-c` | Include external consumers, the default. |
| `--no-consumers` | Hide external consumers. |
| `--include-locals` | Include local symbols. |
| `--depth N` | Limit traversal of external dependencies. |
| `--root PATH` | Choose the project root. |
| `--format FORMAT` | Choose `markdown` or `json`. |
| `--markdown`, `--md` | Use Markdown output. |
| `--json` | Return structured results. |

### impact

[Usage and example](commands.md#impact)

| Option | Effect |
| --- | --- |
| `--depth N`, `--max-depth N` | Limit traversal depth. By default the walk has no depth limit. |
| `--root PATH`, `--project PATH` | Choose the project root. |
| `--symbol NAME`, `-s NAME` | Trace uses of a symbol in the file, optionally qualified as `Type::name`. |
| `--reverse` | Separate production and test paths for a symbol query. |
| `--include-tests` | Show test paths as well as counts. |
| `--limit N` | Limit displayed paths per group. |
| `--all` | Show all paths, overriding the limit. |
| `--json` | Return structured results. |

### hotspots

[Usage and example](commands.md#hotspots)

| Option | Effect |
| --- | --- |
| `--min N` | Set minimum incoming degree. Defaults to zero. |
| `--limit N` | Show up to N files. Defaults to 50. |
| `--all` | Reset a previous explicit limit. Use an explicit large `--limit` to exceed the default. |
| `--leaves` | Show only files with zero incoming neighbors, overriding `--min`. |
| `--coupling` | Include outgoing degree in text. |
| `--root PATH` | Choose the project root. |
| `--json` | Return path, both degrees, line count and category. |

### history

[Usage and example](commands.md#history)

| Option | Effect |
| --- | --- |
| `--at REF` | Start at this revision. Defaults to HEAD. |
| `--limit N` | Return 1 to 1,000 commits. Defaults to 20. |
| `--json` | Include parent revisions and suggested comparisons. |

### diff

[Usage and example](commands.md#diff)

| Option | Effect |
| --- | --- |
| `--since BASE` | Specify the required base Git ref or snapshot path. |
| `--to TARGET` | Choose a second Git ref or snapshot path. |
| `--auto-scan-base` | Compatibility option. Git references are scanned automatically. |
| `--changed-files` | Summarize the changed files. |
| `--problems-only` | Focus on newly introduced problems. |
| `--include-artifacts` | Include generated and vendored files in analysis. |
| `--jsonl` | Emit JSON Lines. |
| `--with-aicx` | Include related AICX history. |
| `--aicx-project ID` | Select the history project, for example `owner/repo`. |

### plan

[Usage and example](commands.md#plan)

| Option | Effect |
| --- | --- |
| `--target-layout SPEC` | Provide mappings such as `core=src/kernel,ui=src/views`. |
| `--markdown`, `--md` | Generate Markdown, the default. |
| `--json` | Generate a JSON plan. |
| `--script`, `--sh` | Generate a shell script for review. |
| `--all` | Generate Markdown, JSON and a shell script. |
| `--output PATH`, `-o PATH` | Choose a destination. With `--all`, omit the extension. |
| `--no-open` | Leave the report closed. |
| `--include-tests` | Include test files. |
| `--min-coupling N` | Set a minimum coupling score from 0 to 1. |
| `--max-module-size N` | Set the size in lines above which a module may be split. |

## Context and reports

### context

[Usage and example](commands.md#context)

| Option | Effect |
| --- | --- |
| `--file PATH` | Focus on one file. |
| `--scope SELECTOR` | Filter by `path`, `tag`, `import` or `reach`, for example `path:src/`. Repeat for multiple selectors. |
| `--scope-mode MODE` | Use `any` for a union, the default, or `all` for an intersection of repeated flags. Comma-separated selectors within one flag always form a union. |
| `--changed` | Focus on changed worktree files. |
| `--task TEXT` | Rank results by the task, within the selected scope. |
| `--project PATH` | Set the project root. |
| `--with-aicx` | Include AICX history when available, the default. |
| `--no-aicx` | Disable the history overlay. |
| `--aicx-project ID`, `--aicx-bucket ID` | Override the project used for history. |
| `--atlas-dir PATH` | Write context cards here instead of the checkout cache. |
| `--clean-legacy-atlas` | Remove stale generated atlas files from `.loctree/context-atlas`. |
| `--format FORMAT` | Choose `markdown` or `json`. |
| `--full` | Emit the complete pack, using JSON unless Markdown is requested. |
| `--json` | Emit the complete pack as JSON. |
| `--markdown`, `--md` | Use Markdown for the summary or the full pack. |
| `--fresh` | Rescan before composing context. |
| `--no-scan` | Read without scanning. The pack may be empty if there is no snapshot. |
| `--no-rescan` | Require a snapshot and warn if stale data is reused. |
| `--fail-stale` | Refuse stale or incompatible snapshots. |

### agent

[Usage and example](commands.md#agent)

| Option | Effect |
| --- | --- |
| `--full-scan` | Rebuild from source. |
| `--scan-all` | Include hidden and ignored files. |

### prism

[Usage and example](commands.md#prism)

| Option | Effect |
| --- | --- |
| `--task TEXT`, `-t TEXT` | Supply one description per flag. Use at least two. |
| `--project PATH` | Set the project root. |
| `--with-aicx` | Include the history overlay when available, the default. |
| `--no-aicx` | Disable the overlay. |
| `--aicx-project ID`, `--aicx-bucket ID` | Choose the history project. |
| `--limit N` | Show up to N examples in each section. Defaults to eight. |
| `--json` | Print a structured comparison. |

### insights

[Usage and example](commands.md#insights)

| Option | Effect |
| --- | --- |
| `--roots DIRS` | Use comma-separated root directories. |

### report

[Usage and example](commands.md#report)

| Option | Effect |
| --- | --- |
| `--output FILE`, `-o FILE` | Choose the HTML destination. |
| `--serve` | Serve the report locally. |
| `--port N` | Choose the local server port. |
| `--editor NAME` | Choose `code`, `cursor`, `windsurf` or `jetbrains` for source links. |

## Findings and policy

### findings

[Usage and example](commands.md#findings)

| Option | Effect |
| --- | --- |
| `--summary` | Print a compact JSON summary. |
| `--json` | Print the full findings JSON unless summary mode is selected. |
| `--root PATH`, `--project PATH` | Choose the project root. |

### health

[Usage and example](commands.md#health)

| Option | Effect |
| --- | --- |
| `--include-tests` | Include test files. |
| `--json` | Print structured counts. |

### audit

[Usage and example](commands.md#audit)

| Option | Effect |
| --- | --- |
| `--include-tests` | Include test files. |
| `--todos`, `-t` | Save a checklist instead of the usual report. |
| `--limit N` | Limit items in each section. JSON reports omissions. |
| `--all` | Remove an earlier section limit. |
| `--no-open` | Save the report without opening it. |
| `--json` | Print structured findings to standard output. |

### follow

[Usage and example](commands.md#follow)

| Option | Effect |
| --- | --- |
| `--handler NAME` | Specify the handler required for `trace`. |
| `--limit N` | Limit the combined result set. |
| `--all` | Clear an explicit result limit. |
| `--workspace-closed` | For unused exports, treat Rust library exports as internal to the workspace. |
| `--class CSV` | For `twins`, select [duplicate classes](#twins). |
| `--offset N` | For `twins`, skip N groups. |

### dead

[Usage and example](commands.md#dead)

| Option | Effect |
| --- | --- |
| `--confidence LEVEL` | Use `normal` (default) or `high`. |
| `--top N`, `--limit N` | Show up to N findings in text. Defaults to 20. |
| `--full`, `--all` | Remove the text result cap. |
| `--path PATTERN` | Filter findings by path instead of supplying a positional filter. |
| `--root PATH`, `--project PATH` | Choose a scan root. |
| `--with-tests`, `--exclude-tests` | Include tests or restore the default exclusion. |
| `--with-helpers` | Include helper files, scripts and documentation. |
| `--with-shadows` | Look for shadow exports. |
| `--with-ambient`, `--include-ambient` | Include TypeScript ambient declarations. |
| `--with-dynamic`, `--include-dynamic` | Include dynamically generated symbols. |
| `--workspace-closed` | Assume library exports in Rust have no consumers outside this workspace. |

### cycles

[Usage and example](commands.md#cycles)

| Option | Effect |
| --- | --- |
| `--path PATTERN` | Restrict results to matching files. |
| `--breaking-only` | Focus on cycles classified as breaking. |
| `--explain` | Request details of cycle classification. |
| `--legacy` | Use the older text format. |
| `--limit N` | Cap the list of cycles. |
| `--all` | Clear an explicit cap. |
| `--include-artifacts` | Include generated or vendored content in the analysis. |

### twins

[Usage and example](commands.md#twins)

| Option | Effect |
| --- | --- |
| `--path DIR` | Choose the project directory. |
| `--limit N` | Cap groups across result types. Nested details can also be limited. |
| `--offset N` | Skip N eligible groups. Defaults to zero. |
| `--all` | Request the full list. |
| `--class CSV` | Filter symbol groups by `EXACT`, `SHAPE_SIMILAR`, `NAME_COLLISION` or `IDIOM`. Use `structural` for the first pair and `naming` for the second. This filter excludes route groups. |
| `--dead-only` | Show exports with no imports. |
| `--subsystems` | Look for overlap between groups of related files. |
| `--ignore-conventions` | Disable framework-specific conventions. |
| `--include-tests` | Include test files. |
| `--include-suppressed` | Also display suppressed findings. |

### coverage

[Usage and example](commands.md#coverage)

| Option | Effect |
| --- | --- |
| `--handlers`, `--handlers-only` | Restrict gaps to handlers. |
| `--events`, `--events-only` | Restrict gaps to events. |
| `--tests` | Show structural test coverage. |
| `--gaps` | Show gaps, the default. Combine with `--tests` for both views. |
| `--include-artifacts` | Include generated or vendored files. |
| `--min-severity LEVEL` | Keep findings at or above `low`, `medium`, `high` or `critical`. |
| `--json` | Print structured results. Combined mode separates tests, gaps and excluded artifacts. |

### lint

[Usage and example](commands.md#lint)

| Option | Effect |
| --- | --- |
| `--policy PATH` | Read rules from this file. By default, look for `.loctree/policy.toml`. |
| `--entrypoints` | List entry points. |
| `--tauri` | Apply Tauri checks. |
| `--fail` | Return a nonzero exit status for error findings. |
| `--sarif` | Emit SARIF for CI consumers. |
| `--no-duplicates` | Hide duplicate sections. |
| `--no-dynamic-imports` | Hide dynamic import sections. |

### suppress

[Usage and example](commands.md#suppress)

| Option | Effect |
| --- | --- |
| `--file PATH` | Restrict the exception to one file. By default it applies across files. |
| `--reason TEXT` | Record why the exception is appropriate. |
| `--path DIR`, `--root DIR` | Choose the project directory. |
| `--list` | List exceptions without supplying a type or symbol. |
| `--remove` | Remove a matching exception by type and symbol. |
| `--clear` | Remove all stored exceptions. No type or symbol is needed. |

### suppressions

[Usage and example](commands.md#suppressions)

| Option | Effect |
| --- | --- |
| `--type KIND` | Repeat or comma-separate kinds to include any matching directive. See the list below. |
| `--summary` | Print counts by kind, the default for an unfiltered inventory. |
| `--json` | Return structured records. |
| `--include-fixtures`, `--no-fixtures` | Include files normally excluded through `.semgrepignore` or restore the default filtering. |
| `--prod`, `--test` | Filter displayed inventory records to production or test files. |
| `--missing-reason` | Display entries without a reason. |
| `--since REF` | Compare with a Git revision to inspect newly added suppressions. |
| `--fail-on RULE` | Exit 2 for a selected kind or for `any`, `new`, `prod`, `missing-reason` or `prod-missing-reason`. Use `--since` to check only additions. The check runs before display filters such as `--prod`. |

The available kinds are `allow`, `dead-code`, `nosemgrep`, `ts-ignore`, `ts-expect-error`, `ts-nocheck`, `eslint-disable`, `noqa`, `type-ignore`, `pylint-disable`, `mypy-ignore`, `shellcheck`, `unsafe`, `unsafe-env-var` and `ignore`.

## Runtime connections

### trace

[Usage and example](commands.md#trace)

| Option | Effect |
| --- | --- |
| `--handler NAME` | Use a named option instead of a positional handler. |

### commands

[Usage and example](commands.md#commands)

| Option | Effect |
| --- | --- |
| `--name PATTERN` | Restrict results to matching command names. |
| `--missing-only`, `--missing` | Show missing handlers. |
| `--unused-only`, `--unused` | Show unused handlers. |
| `--limit N` | Cap the number of results. |
| `--all` | Clear an earlier explicit limit. |
| `--no-duplicates` | Suppress duplicate sections. |
| `--no-dynamic-imports` | Suppress dynamic import sections. |

### events

[Usage and example](commands.md#events)

| Option | Effect |
| --- | --- |
| `--limit N` | Bound event groups across output types and cap nested locations. |
| `--all` | Clear an explicit cap. |
| `--races` | Request checks for race conditions. |
| `--fe-sync` | Show frontend synchronization events in text output. |
| `--include-artifacts` | Include generated and vendored sources. |
| `--no-duplicates` | Hide duplicate sections. |
| `--no-dynamic-imports` | Hide dynamic import sections. |

### pipelines

[Usage and example](commands.md#pipelines)

| Option | Effect |
| --- | --- |
| `--roots DIRS` | Supply comma-separated root directories. |
| `--json` | Emit the Rust channel endpoint inventory. |

### routes

[Usage and example](commands.md#routes)

| Option | Effect |
| --- | --- |
| `--framework NAME` | Filter by `fastapi`, `flask` or `axum`. |
| `--path TEXT` | Match a substring in the route path. |
| `--include-tests` | Include test files. |
| `--roots DIRS` | Supply comma-separated root directories. |

### env-truth

[Usage and example](commands.md#env-truth)

| Option | Effect |
| --- | --- |
| `--md`, `--markdown` | Print Markdown, the default. |
| `--json` | Emit a JSON manifest. |
| `--all` | Include full declaration details in Markdown. |
| `--limit N` | Cap the displayed findings. |
| `--hashes`, `--show-hashes` | Include value hashes, hidden by default. |
| `--name NAME` | Restrict the report to a variable. |
| `--no-orphans`, `--include-orphans` | Hide or include undeclared reads. They are included by default. |
| `--stale-threshold-days N` | Set the age difference for stale override warnings. Defaults to seven days. |
| `--paths PATHS` | Use a comma-separated path list such as `deploy/,k8s/`. |
| `--fail-on KIND` | Exit 2 on a matching warning. See the list below. |

The warning kinds are `stale-sealed-overrides-fresh-plain`, `stale-overrides-fresh`, `multi-source-mismatch`, `orphan-code-reference` and `orphan-declaration`. Use `any` to fail on any warning.

### dist

[Usage and example](commands.md#dist)

| Option | Effect |
| --- | --- |
| `--src DIR` | Set the source directory to scan. |
| `--source-map PATH` | Supply a source map or a directory of maps. Repeat for multiple bundles. |
| `--report PATH` | Save the raw JSON analysis to a file. |
| `--json` | Print machine-readable results. |

### layoutmap

[Usage and example](commands.md#layoutmap)

| Option | Effect |
| --- | --- |
| `--zindex-only`, `--zindex`, `--z-index` | List only z-index values. |
| `--sticky-only`, `--sticky` | List sticky and fixed positions. |
| `--grid-only`, `--grid` | List grid and flex layouts. |
| `--min-zindex N`, `--min-z N` | Keep z-index values at or above N. |
| `--exclude GLOB` | Exclude matching paths. Repeat for more patterns. |
| `--root PATH` | Choose the project root. |
| `--json` | Print structured results. |

## Cache and configuration

### snapshot-path

[Usage and example](commands.md#snapshot-path)

| Option | Effect |
| --- | --- |
| `--project PATH` | Set the project root instead of supplying it positionally. |
| `--verbose`, `-v` | List related artifacts in text mode. |
| `--json` | Include format, artifact paths and Git context. |

### snapshot

[Usage and example](commands.md#snapshot)

| Option | Effect |
| --- | --- |
| `--out PATH` | Set an export destination instead of a positional path. |
| `--in PATH` | Set an import source instead of a positional path. |
| `--rebind` | On import, rewrite the original checkout's root paths for this checkout. Only use this with corresponding source trees. |
| `--project PATH` | Choose the checkout. |
| `--json` | Print a structured transfer summary. |

### doctor

[Usage and example](commands.md#doctor)

| Option | Effect |
| --- | --- |
| `--list` | List cached projects, the default. |
| `--cache` | Show project identity and recent scan metadata. |
| `--scope` | Validate snapshot scope. |
| `--project PATH` | Limit diagnostics to one project. |
| `--fix` | Interactively purge mismatched cache entries and clean stale generated atlas files. |
| `--yes` | Skip repair confirmation. |
| `--json` | Return structured diagnostics. |
| `--include-tests` | Include tests in the older source diagnostic mode. |
| `--apply-suppressions` | Write suggested exclusions to `.loctignore` in the older source diagnostic mode. Review the file afterward. |

### cache

[Usage and example](commands.md#cache)

| Option | Effect |
| --- | --- |
| `--all`, `--global`, `-a` | Target all cache stores for cleanup. |
| `--project DIR`, `-p DIR` | Limit cleanup to a project. |
| `--older-than Nd` | Remove entries older than N days, for example `30d`. For an index of another version, the last access counts as well as the last write. |
| `--max-size SIZE` | Set a size budget such as `1GB`, `500MB` or a byte count. Cleanup removes stores of older versions and unused shared data, then keeps the newest indexes that fit. If the limit is out of reach, `--max-size` alone removes every available index and reports what remains. With `--older-than` also set, an unreachable size limit preserves newer indexes. The command exits nonzero while the cache exceeds the budget. |
| `--force`, `-f` | Skip cleanup confirmation. |

### prune-old-artifacts

[Usage and example](commands.md#prune-old-artifacts)

| Option | Effect |
| --- | --- |
| `--root PATH` | Choose the project root. |
| `--keep N` | Keep the newest N snapshots per directory. Defaults to three. Zero selects every eligible snapshot. |
| `--include-sub` | Also visit nested project artifact directories. |
| `--apply` | Delete the selected files. Without this option the command only previews. |

### onboard

[Usage and example](commands.md#onboard)

| Option | Effect |
| --- | --- |
| `--mode MODE` | Use the terminal wizard (`tui`, default) or local web interface (`http`). |
| `--web`, `--http` | Select HTTP mode. |
| `--scope SCOPE` | Write user settings to `~/.loctree/config.toml` with `user` (default), or repository settings to `.loctree/config.toml` with `project`. |
| `--project PATH`, `--root PATH` | Choose the checkout for project scope. |
| `--port PORT` | Set the local web port. Zero, the default, lets the system choose. |
| `--no-open` | Leave the browser closed in HTTP mode. |
| `--non-interactive` | Write defaults and mark setup complete without prompting. |
| `--install-skill`, `--no-install-skill` | Install or skip the Loctree skill in detected client directories. |
| `--install-mcp`, `--no-install-mcp` | Register or skip the MCP server in detected client configurations. |
| `--install-all`, `--integrations` | Enable both installations. |
| `--reset` | Mark setup incomplete for the selected scope. |

## Help and data access

### help

[Usage and example](commands.md#help)

| Option | Effect |
| --- | --- |
| `--full` | Show all live command names, aliases and migration notes. |
| `--legacy` | Show how to replace older command-line forms. |

### filters

[Usage and example](commands.md#filters)

| Option | Effect |
| --- | --- |
| `--artifact NAME` | Select `snapshot` (default), `agent`, `findings`, `analysis`, `manifest`, `handlers`, `dead` or `circular`. For example, use `loct '.cycles \| length' --artifact findings`. |
| `--snapshot PATH` | Read a specific snapshot file. |
| `--raw-output`, `-r` | Print unquoted strings. |
| `--compact-output`, `-c` | Print compact JSON. |
| `--exit-status`, `-e` | Set exit status according to the result's truth value. |
| `--arg NAME VALUE` | Bind a string variable. |
| `--argjson NAME JSON` | Bind a JSON value. |
