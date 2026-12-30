# Loctree command reference

Run `loct scan` in a Git checkout to build a project snapshot. Then choose a
command below. The examples use the `loct` executable. Replace project paths,
identifiers and revisions with values from your checkout.

## Which command should I use?

| Question | Start here |
| --- | --- |
| What does this project contain? | [repo-view](#repo-view) for a summary, [tree](#tree) for files and line counts |
| Where does this identifier occur? | [find](#find) for text and symbol search, [body](#body) to read a definition |
| Who depends on this file? | [slice](#slice) for direct relationships, [impact](#impact) for transitive consumers |
| How did dependencies change? | [history](#history) to select a revision, [diff](#diff) to compare it |
| Which findings need review? | [findings](#findings) for results, [follow](#follow) to investigate one category |
| Is the scan current? | [info](#info) for the active snapshot, [doctor](#doctor) for project and cache checks |

## Reading the examples

In syntax lines, uppercase words are values to supply, brackets mark optional
parts and `...` allows multiple values. Omitted project paths generally use
the current directory. Each command links to its [options](options.md).
For the help installed with your build, run `loct --help-full` or
`loct COMMAND --help`.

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

Automatic graph queries refresh when eligible files appear, return, disappear,
move or change contents. The same freshness rules apply outside Git when the
non-Git scan flag is set. Questions already waiting can use the same scan,
even during edits. Every answer from a scan that saw inputs change carries
a warning, and that graph stays out of the saved index. Checkout lock waits
are capped at 60 seconds per request.

### auto

`loct auto [OPTIONS] [PATHS...]`

Scan a project and analyze its dependencies, exports and potential problems. Running
`loct` without a command selects this mode.

```sh
loct auto --full-scan
```

[auto options](options.md#auto)

### scan

`loct scan [OPTIONS] [PATHS...]`

Build or refresh a snapshot without running the full analysis. Run this first when
you need a current index for subsequent queries.

```sh
loct scan
```

[scan options](options.md#scan)

### watch

`loct watch [MODE] [OPTIONS] [PATHS...]`

Keep the snapshot current as files change. Choose one mode. The watch lock belongs to
the canonical project root. Exit 75 means another process holds the lock.

```sh
loct watch --wait=30
```

[watch options](options.md#watch)

### repo-view

`loct repo-view [PROJECT]`

Get an overview of the repository, including languages, high-dependency files and
analysis results. Supply a project directory to inspect a different checkout.

```sh
loct repo-view .
```

[repo-view options](options.md#repo-view)

### tree

`loct tree [OPTIONS] [PATHS...]`

List physical files and directories with measured line counts. An unreadable or
binary file can appear without a count. In JSON, a missing count is null and an empty
text file has zero lines.

```sh
loct tree --files --match 'test|spec'
```

[tree options](options.md#tree)

### info

`loct info [PATH]`

Read snapshot metadata, the detected stack and the analysis summary. Check whether
Loctree reused the cache, rebuilt from source or made a temporary scan.

```sh
loct info --json
```

[info options](options.md#info)

### manifests

`loct manifests [PATHS...]`

Summarize detected project manifests, including Cargo, npm and Python package
metadata.

```sh
loct manifests
```

[manifests options](options.md#manifests)

### inventory

`loct inventory [PROJECT] [OPTIONS]`

Stream one coverage record followed by file records in JSON Lines. The ratio compares
the snapshot file count with the Git HEAD file count. Exit 3 means the ratio fell
below 0.95. Exit 2 means the snapshot was unavailable. A missing ratio gives no
coverage guarantee.

```sh
loct inventory --receipt-only
```

[inventory options](options.md#inventory)

### atlas

`loct atlas [PROJECT] [OPTIONS]`

Write a small index of the repository overview, inventory and findings. The index
points to the underlying data. Read the coverage record before relying on it. Exit 2
means the snapshot was unavailable and exit 3 means coverage was below 0.95.

```sh
loct atlas --json
```

[atlas options](options.md#atlas)

### anchors

`loct anchors --format json [PATH]`

Emit stable file and symbol references that follow the [anchor
schema](../contracts/loctree.anchors.v1.schema.json).

```sh
loct anchors --format json
```

[anchors options](options.md#anchors)

## Search and read source

### find

`loct find [QUERY...] [OPTIONS]` · `loct f`

Search for exact identifiers by default. Separate terms or a simple `A|B` match
either identifier. For discovery, separate terms run separate searches, while one
quoted phrase requires all terms. Check the resolved file scope before interpreting
an empty result.

```sh
loct find parse_body_command --where-symbol
```

Literal and regex searches distinguish files left out by policy from files
they could not read or decode. A zero with complete read coverage exits 0 and
lists known omissions such as private, ignored and binary files. A zero with
a read or UTF-8 decoding failure exits 1. Private file contents are never
searched. In JSON, `literal_trust` and `regex_trust` report
`absence_trustworthy_for_scanned`. For repository-wide searches,
`absolute_absence_trustworthy` is false because paths outside the scanned set
can still contain matches.

[find options](options.md#find)

### occurrences

`loct occurrences IDENT [OPTIONS]`

Find occurrences of an identifier, including local variables without a symbol entry.
For example, `id` does not match inside `valid`. Results cover the stated set of
indexed sources.

```sh
loct occurrences Config --paths-only
```

[occurrences options](options.md#occurrences)

### query

`loct query KIND TARGET [OPTIONS]` · `loct q`

Ask one graph question. Use `who-imports FILE` for direct dependents,
`where-symbol SYMBOL` for definitions, `component-of FILE` for module membership or
`swift-types FILE` for type-position references. `swift-type-refs` also selects the
Swift query.

```sh
loct query where-symbol Config --limit 10
```

[query options](options.md#query)

### body

`loct body SYMBOL [OPTIONS]`

Read a definition or a line range. Use `loct body FILE:START-END` with an exact
indexed path and inclusive, one-based line numbers. For symbol queries, check the
reported extent when the analyzer can only identify a window around the match.

```sh
loct body loctree-rs/src/cli/parser/core.rs:5-14
```

[body options](options.md#body)

### tagmap

`loct tagmap KEYWORD [OPTIONS] [ROOT]`

Find relevant filenames, indexed symbol facts and unused exports together. Put the
keyword first.

```sh
loct tagmap auth --limit 10
```

[tagmap options](options.md#tagmap)

## Dependencies and changes

### slice

`loct slice FILE [OPTIONS]` · `loct s`

Inspect one file together with its dependencies and the files that import it. Use a
project-relative path.

```sh
loct slice loctree-rs/src/git.rs --depth 1
```

[slice options](options.md#slice)

### focus

`loct focus DIRECTORY [OPTIONS]`

Inspect the files inside a directory, their internal links, external dependencies and
consumers outside the directory.

```sh
loct focus loctree-rs/src/cli/ --depth 1
```

[focus options](options.md#focus)

### impact

`loct impact FILE [OPTIONS]` · `loct i`

Walk direct and transitive consumers of a file. Check runtime registration, generated
code and build configuration separately when a file appears to have no dependents.

```sh
loct impact loctree-rs/src/git.rs --depth 2
```

[impact options](options.md#impact)

### hotspots

`loct hotspots [OPTIONS]`

Rank files by the number of distinct indexed files that refer to them. Multiple edges
between the same pair count once. This measures static dependency degree. A runtime
entry point can have no incoming edges.

```sh
loct hotspots --min 5 --coupling
```

[hotspots options](options.md#hotspots)

### history

`loct history [FILE] [OPTIONS]`

List Git commits without scanning. A file path is relative to the current directory
and filters the timeline. Suggested structural comparisons cover the whole repository
and compare each commit with its first parent, including for merges.

```sh
loct history --limit 5 --json
```

[history options](options.md#history)

### diff

`loct diff --since BASE [--to TARGET] [OPTIONS]`

Compare files, symbols, dependency edges and new problems between revisions. Without
a target, compare the base with the current working tree, including uncommitted
changes.

```sh
loct diff --since HEAD --changed-files
```

[diff options](options.md#diff)

### plan

`loct plan [OPTIONS] [PATHS...]` · `loct p`

Preview possible file moves based on path conventions and coupling. This feature is
experimental. Review every destination for collisions, check manifests and run tests
before using any generated script.

```sh
loct plan --json
```

[plan options](options.md#plan)

## Context and reports

### context

`loct context [OPTIONS]`

Prepare repository context for a task. The Markdown summary includes a reading path
through detailed cards. Use `--full` for the complete pack and `--no-aicx` to omit
the history overlay.

```sh
loct context --scope path:src/ --task 'inspect imports' --no-aicx
```

[context options](options.md#context)

### agent

`loct agent [OPTIONS] [PATHS...]`

Run automatic analysis and emit a JSON bundle with handlers, duplicates, unused
exports, cycles and lint findings. Loctree also saves the bundle in the artifact
directory.

```sh
loct agent
```

[agent options](options.md#agent)

### prism

`loct prism --task TEXT --task TEXT [OPTIONS]`

Compare which files and symbols different descriptions of the same task retrieve.
Review examples of agreement and divergence to refine the wording.

```sh
loct prism --task 'load configuration' --task 'parse settings' --no-aicx
```

[prism options](options.md#prism)

### insights

`loct insights [PATHS...]`

Look for large files, shared names across languages and missing handlers.

```sh
loct insights
```

[insights options](options.md#insights)

### report

`loct report [OPTIONS] [PATHS...]`

Write an HTML report and analysis artifacts. Use a custom output path to keep
separate reports. Set `LOCT_OPEN_BROWSER=0` to disable automatic browser opening.

```sh
loct report --output analysis.html
```

[report options](options.md#report)

## Findings and policy

### findings

`loct findings [OPTIONS] [PATHS...]`

Print a short text overview of the findings. Choose summary JSON for counts or full
JSON for individual records.

```sh
loct findings --summary
```

[findings options](options.md#findings)

### health

`loct health [OPTIONS] [PATHS...]` · `loct h`

Summarize cycles, unused exports and duplicate names. Use the individual commands to
investigate specific results.

```sh
loct health --json
```

[health options](options.md#health)

### audit

`loct audit [OPTIONS] [PATHS...]`

Save a Markdown report of cycles, unused exports, duplicate symbols and related
findings. The text summary includes the saved path. Use JSON for processing in
scripts.

```sh
loct audit --no-open --limit 25
```

[audit options](options.md#audit)

### follow

`loct follow [SCOPE] [OPTIONS] [PATHS...]`

Investigate one signal or a combination. Scopes are `all` (default), `dead`,
`cycles`, `twins`, `hotspots`, `trace`, `commands`, `events` and `pipelines`. The
trace scope follows a Tauri handler.

```sh
loct follow hotspots --limit 10
```

[follow options](options.md#follow)

### dead

`loct dead [OPTIONS] [PATH]` · `loct d` · `loct unused`

Review potentially unused exports. A bare path filters the results within the
project. Set `--root` to scan a different project. Check external callers and dynamic
registrations before deleting code.

```sh
loct dead --confidence high --top 10
```

[dead options](options.md#dead)

### cycles

`loct cycles [OPTIONS] [PATHS...]` · `loct c`

Find circular import chains. Inspect the initialization order and how values are
accessed before deciding whether a cycle causes a failure.

```sh
loct cycles --json
```

[cycles options](options.md#cycles)

### twins

`loct twins [OPTIONS] [PATH]` · `loct t`

Inspect duplicate exports, overlapping routes, exports without importers and
re-export patterns. Text output defaults to 20 groups. JSON returns the complete set
unless paginated. Examine totals and omitted counts before drawing conclusions from a
page.

```sh
loct twins --class structural --limit 10
```

[twins options](options.md#twins)

### coverage

`loct coverage [OPTIONS] [PATHS...]`

Check test imports and references against callable exports, handlers and events. This
is static evidence. Loctree does not run the tests or measure executed lines. Rust
inline tests can receive heuristic credit.

```sh
loct coverage --tests --gaps --json
```

[coverage options](options.md#coverage)

### lint

`loct lint [OPTIONS] [PATHS...]`

Check graph policy, entry points and application bridges. Use a language-specific
linter separately for syntax and style.

```sh
loct lint --fail --sarif
```

[lint options](options.md#lint)

### suppress

`loct suppress TYPE SYMBOL [OPTIONS]`

Record a reviewed exception in `.loctree/suppressions.toml`. Types are `twins`,
`dead_parrot`, `dead_export` and `circular`. Use `loct suppress --list` to review
exceptions before changing them.

```sh
loct suppress --list
```

[suppress options](options.md#suppress)

### suppressions

`loct suppressions [OPTIONS] [ROOT]`

Inventory source directives such as Rust attributes, linter exceptions, ignored tests
and unsafe blocks. This command looks in source files. Use `suppress` to manage
Loctree's own exceptions.

```sh
loct suppressions --type allow --type ignore --summary
```

[suppressions options](options.md#suppressions)

## Runtime connections

### trace

`loct trace HANDLER [ROOTS...]`

Check a Tauri handler's definition, registration and frontend invocations. Supply its
exposed or internal name.

```sh
loct trace greet
```

[trace options](options.md#trace)

### commands

`loct commands [OPTIONS] [PATHS...]`

Match Tauri frontend calls to backend handlers. Inspect missing registrations and
unused handlers separately. Use JSON to inspect matched pairs too.

```sh
loct commands --missing-only
```

[commands options](options.md#commands)

### events

`loct events [OPTIONS] [PATHS...]`

Inspect event emitters and listeners. JSON can be an array of bridges or an object
containing additional observations and pagination metadata. For Rust channel
endpoints, use `loct pipelines --json`.

```sh
loct events --limit 10
```

[events options](options.md#events)

### pipelines

`loct pipelines [PATHS...]`

Summarize events, commands and risks in text. JSON reports observed Rust channel
creation, send and receive sites. Source observations alone cannot establish that the
endpoints communicate at runtime.

```sh
loct pipelines --json
```

[pipelines options](options.md#pipelines)

### routes

`loct routes [OPTIONS] [PATHS...]`

List literal Python FastAPI and Flask decorators and simple Rust Axum registrations.
For chained Axum methods only the first method is recognized. Dynamic routing, nested
mounts and TypeScript frameworks can be absent.

```sh
loct routes --framework axum
```

[routes options](options.md#routes)

### env-truth

`loct env-truth [OPTIONS] [PATHS...]` · `loct envtruth`

Compare environment variable declarations and source reads to find missing or
conflicting configuration. Encrypted values are identified by their format markers.
See [precedence](../env-truth-precedence.md) for override rules.

```sh
loct env-truth --name DATABASE_URL
```

[env-truth options](options.md#env-truth)

### dist

`loct dist --src DIR --source-map PATH [OPTIONS]`

Compare source files with one or more production source maps to see which chunks
contain them. Where a map lacks symbol or line evidence, the result falls back to
file-level coverage. This analysis also refreshes report artifacts.

```sh
loct dist --src src/ --source-map dist/
```

[dist options](options.md#dist)

### layoutmap

`loct layoutmap [OPTIONS]`

Find possible CSS stacking conflicts, fixed or sticky elements, and grid or flex
layouts across CSS and SCSS sources.

```sh
loct layoutmap --min-zindex 100
```

[layoutmap options](options.md#layoutmap)

## Cache and configuration

### snapshot-path

`loct snapshot-path [PROJECT] [OPTIONS]`

Locate a project's snapshot without loading the graph. Exit 2 means the path resolved
but no snapshot exists. Use `loct scan` to create one.

```sh
loct snapshot-path --json
```

[snapshot-path options](options.md#snapshot-path)

### snapshot

`loct snapshot export FILE [OPTIONS]`

Save the current snapshot as a portable JSON file without rescanning. To load one,
run `loct snapshot import FILE`. Import writes the checkout cache and refuses
incompatible analysis versions.

```sh
loct snapshot export snapshot.json
```

[snapshot options](options.md#snapshot)

### doctor

`loct doctor [OPTIONS]`

Inspect cached project identities, snapshot scope and scan metadata. Start with a
read-only check before selecting repair mode.

```sh
loct doctor --cache --scope --project .
```

[doctor options](options.md#doctor)

### cache

`loct cache ACTION [OPTIONS]`

Use `list` to inspect cached projects, `stats` for space usage or `clean` to remove
snapshots. The actions `prune`, `gc` and `clear-stale` also select cleanup. Review
the selection before confirming removal.

```sh
loct cache stats
```

[cache options](options.md#cache)

### prune-old-artifacts

`loct prune-old-artifacts [PATH] [OPTIONS]`

Preview removal of older branch snapshots under `.loctree/`. Review the preview
before applying it. Avoid changing the tree during cleanup. A failed operation may
have removed some files.

```sh
loct prune-old-artifacts --keep 5
```

[prune-old-artifacts options](options.md#prune-old-artifacts)

### onboard

`loct onboard [OPTIONS]`

Configure Loctree and optionally install assistant integrations. Choose project scope
to keep preferences local to the checkout.

```sh
loct onboard --scope project
```

[onboard options](options.md#onboard)

## Help and data access

### help

`loct help [COMMAND]`

Read help without launching the command. The alternative form is
`loct COMMAND --help`. Use `loct --version` to identify a build.

```sh
loct help find
```

[help options](options.md#help)

### filters

Use `loct 'FILTER' [OPTIONS]` to query JSON data. Put the expression in single quotes
to protect it from shell expansion. The default input is the snapshot. See [query
mode](../02_query_mode.md) or run `loct help jq` for more examples.

```sh
loct '.files | length'
```

[filters options](options.md#filters)

## Migrating older commands

Use `loct twins --subsystems` for subsystem comparison after the removal of
`crowd`. For the former `sniff` and `zombie` analyses, start with
`loct findings`. Pass `--version` as a flag. For a JSON filter,
use the [quoted expression](#filters) form. See `loct help jq` for details.
