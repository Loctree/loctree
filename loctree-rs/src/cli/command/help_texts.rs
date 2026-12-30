//! Static help text constants for CLI commands.
//!
//! Each constant provides detailed usage documentation for a specific command.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

pub(super) const AUTO_HELP: &str =
    "loct auto - Full auto-scan with stack detection (default command)

USAGE:
    loct auto [OPTIONS] [PATHS...]
    loct [OPTIONS] [PATHS...]    # 'auto' is the default command

DESCRIPTION:
    Performs a comprehensive analysis of your codebase:
    - Detects project type and language stack automatically
    - Builds dependency graph and import relationships
    - Analyzes code structure and exports
    - Identifies potential issues (dead code, cycles, etc.)

OPTIONS:
    --full-scan          Force full rescan (ignore cache)
    --scan-all           Scan all files including hidden/ignored
    --no-duplicates      Hide duplicate export sections in CLI output
    --no-dynamic-imports Hide dynamic import sections in CLI output
    --help, -h           Show this help message

ARGUMENTS:
    [PATHS...]           Root directories to scan (default: current directory)

EXAMPLES:
    loct                         # Auto-scan current directory
    loct auto                    # Explicit auto command
    loct auto --full-scan        # Force full rescan
    loct auto src/ lib/          # Scan specific directories
    loct context                 # Agent-ready Markdown ContextPack (preferred)
    loct context --json          # Full ContextPack JSON for tooling

See `loct --help-legacy` for deprecated flag migration.";

pub(super) const AGENT_HELP: &str =
    "loct agent - Agent bundle JSON (shortcut for auto --agent-json)

USAGE:
    loct agent [PATHS...]

DESCRIPTION:
    Runs the auto scan and emits a single JSON tuned for AI agents:
    full handlers, duplicates, dead exports, dynamic imports, cycles, and lint findings,
    plus prioritized quick wins and top files for context anchoring.
    The bundle is also saved to the artifacts dir (cache by default; set LOCT_CACHE_DIR to override).

OPTIONS:
    --full-scan          Force full rescan (ignore cache)
    --scan-all           Scan all files including hidden/ignored
    --help, -h           Show this help message

ARGUMENTS:
    [PATHS...]           Root directories to scan (default: current directory)

EXAMPLES:
    loct agent                   # Agent bundle for current directory
    loct agent src/              # Agent bundle for src/";

pub(super) const SCAN_HELP: &str = "loct scan - Build/update snapshot for current HEAD

USAGE:
    loct scan [OPTIONS] [PATHS...]

DESCRIPTION:
    Scans the codebase and updates the internal snapshot database.
    Builds the dependency graph and prepares data for other commands.
    Unlike 'auto', it only builds the snapshot without extra analysis.

    With `--watch`, runs a long-lived loop and is gated by a per-repo
    single-instance lock (`.loctree/scan.lock`). A second `--watch` for
    the same repo refuses to start and exits with code 75
    (EX_TEMPFAIL) — pass `--replace` to recycle the holder or
    `--wait[=SECONDS]` to block until it exits. `loct watch` is the
    preferred surface for the same loop (foreground / background / LSP
    co-process).

OPTIONS:
    --full-scan       Force full rescan, ignore cached data
    --scan-all        Include hidden and ignored files
    --watch           Watch for changes and re-scan automatically
    --replace         (with --watch) SIGTERM the current --watch holder
                      and take over the lock
    --wait[=SECONDS]  (with --watch) Block until the lock is free;
                      no value = wait indefinitely
    --help, -h        Show this help message

ANALYZER UPGRADES:
    Queries automatically reparse caches from incompatible analysis generations.
    --no-scan / --fail-stale refuse obsolete facts without writing caches.
    Run `loct scan` to refresh. Compatible builds share warm analysis caches.

ARGUMENTS:
    [PATHS...]        Root directories to scan (default: current directory)

EXIT CODES:
    0   Watcher exited cleanly.
    1   Watcher failed (IO / parse / runtime error).
    75  Lock held by another `--watch` process (EX_TEMPFAIL). Use
        --replace or --wait to recover.

EXAMPLES:
    loct scan                            # Scan current directory
    loct scan --full-scan                # Force complete rescan
    loct scan src/ lib/                  # Scan specific directories
    loct scan --scan-all                 # Include all files (even hidden)
    loct scan --watch                    # Watch mode with live refresh
    loct scan --watch --replace          # Take over from an existing watcher
    loct scan --watch --wait=30          # Block up to 30s, then fail";

pub(super) const WATCH_HELP: &str = "loct watch - Single-instance watch loop with co-processes

USAGE:
    loct watch [MODE] [OPTIONS] [PATHS...]

DESCRIPTION:
    The new shape of `loct scan --watch`. Same locked watch loop, but
    with mode flags that bring up the surface you actually want:

      --dev       Foreground watcher (default). Equivalent to today's
                  `loct scan --watch`, but with the single-instance
                  lock enforced.
      --bg        Daemonize: re-spawn detached and exit. Logs land in
                  `.loctree/watch.log`. Returns immediately.
      --lsp       Foreground watcher + co-spawned `loctree-lsp`. The
                  LSP child shares the watch lock and shuts down when
                  the parent exits.
      --http      Foreground watcher + co-spawned `loctree-mcp` over
                  streamable-http. The MCP child binds on
                  `127.0.0.1:<--port>` (default 5174) and exposes the
                  full MCP tool surface at `/mcp` for HTTP-capable
                  agent clients. A private supervision pipe stops the
                  child when its watcher parent exits.
      --report    Foreground watcher + in-process HTTP server on
                  `127.0.0.1:<--port>` (default 5075) serving
                  the checkout cache. The report is re-rendered
                  after every snapshot save; rapid file events are
                  naturally throttled by `loct report --output ...`
                  child concurrency.

    The single-instance lock lives at `.loctree/scan.lock` keyed by the
    canonical snapshot root. `.`, `./`, `/abs/path/to/repo`, and a path
    with a trailing slash all resolve to the same lock. The lock is
    kernel-level advisory (flock on Unix, LockFileEx on Windows) and
    self-heals across SIGKILL because it lives on a file descriptor.

OPTIONS:
    --dev | --bg | --lsp | --http | --report   Pick a mode (--dev default)
    --full-scan                                Force full initial rescan
    --scan-all                                 Include hidden / ignored files
    --replace                                  SIGTERM the current holder
    --wait[=SECONDS]                           Block until lock is free
    --port <N>                                 Port for --report (default 5075)
                                               or --http (default 5174)
    --help, -h                                 Show this help

ARGUMENTS:
    [PATHS...]   Root directories to watch (default: current directory)

EXIT CODES:
    0   Watcher exited cleanly (or `--bg` parent successfully forked).
    1   Watcher failed (IO / parse / runtime error).
    75  Lock held by another --watch process (EX_TEMPFAIL).

EXAMPLES:
    loct watch                           # Foreground watch on .
    loct watch --bg                      # Background daemon; log to .loctree/watch.log
    loct watch --lsp                     # Watch + co-spawned loctree-lsp
    loct watch --http                    # Watch + streamable-http MCP on :5174
    loct watch --report --port 5080      # Watch + live HTML report on :5080
    loct watch --replace                 # Take over an existing watcher
    loct watch --wait=60 src/            # Block up to 60s waiting for lock";

pub(super) const TREE_HELP: &str = "loct tree - Display LOC tree / structural overview

USAGE:
    loct tree [OPTIONS] [PATHS...]

DESCRIPTION:
    Hierarchical tree of selected physical files with text line counts.
    Binary, invalid UTF-8 and unreadable files remain listed without LOC
    (JSON: null); empty text has 0 LOC. Summary LOC totals use measured files.
    Similar to 'tree' but with LOC and gitignore handling.

OPTIONS:
    --depth <N>, -L <N>    Maximum depth (default: unlimited)
    --summary [N]          Show top N largest items (default: 5)
    --top [N]              Only show top N largest items (default: 50)
    --loc <N>              Mark items >= N LOC in size summaries/highlights;
                           does not filter the rendered tree
    --min-loc <N>          Alias for --loc
    --show-hidden, -H      Include hidden files/directories
    --find-artifacts       Highlight build/generated artifacts
    --show-ignored         Show gitignored files
    --files                Print matching file paths only, one per line
    --match <REGEX>        Filter output paths by regex
    --help, -h             Show this help message

ARGUMENTS:
    [PATHS...]             Roots to analyze (default: current directory)

EXAMPLES:
    loct tree                       # Full tree
    loct tree --depth 3             # Limit depth
    loct tree --summary 10          # Top 10 largest
    loct tree --loc 100             # Highlight/summarize items >=100 LOC
    loct tree src/ --show-hidden    # Include dotfiles
    loct tree server --files --match 'test|route' # Exact file list for report/gate work";

pub(super) const SLICE_HELP: &str = "loct slice - Extract file + dependencies and consumers for AI context

USAGE:
    loct slice <TARGET_PATH> [OPTIONS]

DESCRIPTION:
    Extracts a 'holographic slice' - the target file, its dependencies, and
    the files that import it.
    Perfect for feeding focused context to AI assistants.

    Shows both what the file USES and what USES it by default. For the old
    dependency-only view, pass --no-consumers.

OPTIONS:
    --consumers, -c    Include reverse dependencies (default; compatibility no-op)
    --no-consumers     Hide reverse dependencies (old dependency-only behavior)
    --depth <N>        Maximum dependency depth to traverse
    --root <PATH>      Project root for resolving imports
    --project <PATH>   Alias for --root (same spelling as context/find)
    --rescan           Force snapshot update (includes new/uncommitted files)
    --include-locals   Include local symbols alongside exports
    --include-untracked Slice an untracked file in-memory without a full rescan
    --help, -h         Show this help message

EXAMPLES:
    loct slice src/main.rs              # File + deps + consumers
    loct slice src/utils.ts --no-consumers # Dependency-only view
    loct slice lib/api.ts --depth 2     # Limit to 2 levels
    loct slice src/new-file.ts --rescan # Slice a newly created file

RELATED COMMANDS:
    loct query who-imports <file>    Find all importers
    loct context                     Agent-ready ContextPack (preferred over legacy --for-agent-feed)
    loct focus <dir>                 Slice for a directory";

pub(super) const CONTEXT_HELP: &str = "loct context - Emit an agent-ready ContextPack

USAGE:
    loct context [OPTIONS]

OPTIONS:
    --file <PATH>      Focus the context pack on a specific file
    --scope <SELECTOR> Deterministic structural filter (repeatable).
                       Default: multiple --scope flags are OR (union).
                       Comma-joined selectors (`path:a,path:b`) are always OR.
                       Kinds: path, tag, import, reach. Unknown kinds fail loudly.
    --scope-mode <all|any>
                       Combine repeated --scope flags: any = OR/union (default),
                       all = AND/intersection. Comma-joined values are always a union.
    --atlas-dir <PATH> Write the Context Atlas to this directory.
                       Default: the checkout cache `context-atlas` directory.
    --clean-legacy-atlas
                       Safely remove stale Loctree-generated files from in-tree
                       `.loctree/context-atlas` (preserves non-Loctree files)
    --changed          Limit to files changed in the current git worktree
    --task <TEXT>      Semantic task hint; ranks within --scope when scope is present
    --with-aicx        Query live AICX memory instead of the cached overlay
    --no-aicx          Disable the default AICX memory overlay
    --project <PATH>   Project root for identity and snapshot scope
    --aicx-project <ID> Override AICX project identity used by the memory overlay
    --aicx-bucket <ID> Alias for --aicx-project
    --format <FMT>     Output format: markdown (default) or json
    --full             Output the full ContextPack (JSON by default)
    --json             Output full ContextPack JSON
    --markdown, --md   Output Markdown (lossless pill by default; full Markdown with --full)
    --fresh            Force a fresh scan before composing context
    --no-scan          Read without scanning, allowing an empty pack if missing
    --no-rescan        Require a snapshot and warn on stale reuse without scanning
    --fail-stale       Refuse stale or incompatible snapshots with an error
    --help, -h         Show this help message

LOSSY LIMITS (OPT-IN ONLY):
    Default Markdown pill and full ContextPack emit all sections and entries
    without silent caps. Set LOCT_CONTEXT_LIKELY_TESTS_LIMIT or
    LOCT_CONTEXT_MEMORY_LIMIT only when explicit trimming is desired.

EXAMPLES:
    loct context
    loct context --file Cargo.toml
    loct context --scope \"path:loctree-rs/src/cli/\"
    loct context --scope path:loctree-rs/src --scope path:loctree-mcp/src
    loct context --scope path:src/ --scope path:README.md --scope-mode all
    loct context --atlas-dir /tmp/context-atlas
    loct context --scope \"path:loctree-rs/src,path:loctree-mcp/src\"
    loct context --scope path:core --task \"hold-mods versus hands-off\"
    loct context --scope path:src/agent/ --task \"fix SSE retry behavior\" --full --markdown
    loct context --scope \"context-pipeline\"
    loct context --scope \"context-pipeline\" --task \"cache invalidation\"
    loct context --task \"fix dead exports\"
    loct context --full
    loct context --full --markdown";

pub(super) const REPO_VIEW_HELP: &str = "loct repo-view - Repository overview for AI agents

USAGE:
    loct repo-view [PROJECT]

DESCRIPTION:
    First-class CLI counterpart of the MCP repo-view tool, with an optional
    project path. For full agent-ready context prefer `loct context`.

ARGUMENTS:
    [PROJECT]       Project root to analyze (default: current directory)

EXAMPLES:
    loct repo-view
    loct repo-view /path/to/project";

pub(super) const PRISM_HELP: &str = "loct prism - Compare task framings and score conceptual smear

USAGE:
    loct prism --task <TEXT> --task <TEXT> [OPTIONS]

DESCRIPTION:
    Builds ContextPacks for multiple task framings, compares the surfaces they
    retrieve, and emits the 0..15 Prism Score.

OPTIONS:
    --task <TEXT>             Task framing to compare (repeat at least twice)
    --project <PATH>          Project root for snapshot and identity
    --aicx-project <BUCKET>   Override AICX project bucket
    --aicx-bucket <BUCKET>    Alias for --aicx-project
    --with-aicx               Include AICX memory overlay (default)
    --no-aicx                 Disable AICX memory overlay
    --limit <N>               Maximum examples per section (default: 8)
    --json                    Emit JSON report
    --help, -h                Show this help message

EXAMPLES:
    loct prism --task \"auth\" --task \"auth core\" --task \"auth core portal\"
    loct prism --project . --aicx-project loctree --task \"review\" --task \"scoring\" --json";

pub(super) const FOLLOW_HELP: &str = "loct follow - Unified signal follower

USAGE:
    loct follow [SCOPE] [OPTIONS] [PATHS...]

SCOPES:
    all, dead, cycles, twins, hotspots, trace, commands, events, pipelines

    The events scope also covers C-family runtime bridges: NotificationCenter
    post/observe pairs and @selector targets (Heuristic provenance).

OPTIONS:
    --handler <NAME>        Handler name for trace scope
    --limit <N>             Global result bound across aggregate output families
    --workspace-closed      Treat pub in library crates as crate-internal (dead)
    --help, -h              Show this help message

EXAMPLES:
    loct follow
    loct follow dead
    loct follow cycles --limit 20
    loct follow events
    loct follow trace --handler my_command";

pub(super) const FIND_HELP: &str =
    "loct find - Exact literal search by default; broad discovery on request

USAGE:
    loct find [QUERY...] [OPTIONS]

DESCRIPTION:
    Plain `loct find QUERY` scans source bytes for exact identifier-boundary
    occurrences. This is the truth layer and the same substrate as
    `loct occurrences`. Use `--discover` for the broad AST/parameter/fuzzy
    engine described below.

    Discovery query forms using the explicit --discover switch:
    - Split-mode (multiple args): `loct find --discover Foo Bar Baz`
        Runs separate searches per term and prints a cross-match summary of files
        that match 2+ queries.
    - AND-mode (single arg with spaces): `loct find --discover \"Foo Bar Baz\"`
        Treats whitespace as AND and prints only the intersection (files matching
        all terms). This avoids the legacy \"auto-OR\" behavior.
    - Regex OR (explicit `|`): `loct find --discover \"Foo|Bar|Baz\"`
        Preserves regex OR and enables built-in cross-match output.
    - Legacy OR: `loct find --discover --or Foo Bar Baz`
        Forces old behavior (combines terms with `|`).

    Mode selectors such as --symbol, --similar, --dead, --exported, and a
    discovery-only --lang filter also select the discovery engine implicitly.

    Returns three types of matches:
    - Symbol Matches: exported functions, classes, types
    - Parameter Matches: function parameter names (NEW in 0.8.4)
    - Semantic Matches: similar symbol names (fuzzy matching)

    NOT impact analysis - for dependency impact, use 'loct impact'.
    NOT dead code detection - use 'loct dead' or 'loct twins'.

DEFAULT vs --discover:
    Default `find` is literal truth. Primary results are LITERAL ONLY; fuzzy
    suggestions stay in a separate labeled section and never become matches.
    `--literal` remains an explicit, backward-compatible spelling of the default.
    Multi-pattern OR is first-class on the literal substrate:
      loct find A B                  # exact OR of identifiers
      loct find 'A|B'                # same (simple segments — not regex)
    Use `--regex` for real patterns (metacharacters). `--discover` opts into
    the broad symbol/parameter/semantic candidate engine.

TEXT COVERAGE:
    A zero with readable inputs exits 0 and applies to the scanned files.
    Private, ignored and binary files are listed as intentional exclusions.
    A zero with a read or UTF-8 decoding failure exits 1. In JSON, check
    absence_trustworthy_for_scanned in literal_trust or regex_trust.

OPTIONS:
    --literal            Explicit alias for default literal truth mode
    --preset cursor      Add cursor terms and a Swift surface audit; query optional
    --exclude-tests      Exclude test hits in literal/regex/discovery
    --with-aicx          Include historical decisions and their code impact
    --aicx-project NAME  Scope historical search to owner/repo
    --discover           Broad AST/parameter/fuzzy candidate search
    --regex              Regex over raw file text with coverage accounting
    --where-symbol       Symbol definition lookup via symbol_graph (incl. Swift/ObjC/C/C++)
    --who-imports        Reverse dependency lookup (same graph path as query who-imports)
    --whole-token        In literal mode, treat '-' as token-internal
    --group-by-file      In literal mode, include a per-file rollup
    -c, --count-only      Literal/regex: counters without occurrences (--slim alias)
    --paths-only         Literal/regex: unique matching paths, with scope/counts
    --compact            In literal mode, terse path:line human output
    --include-untracked  Literal/regex only: scan git-untracked sources in-memory
    --offset <N>         In literal mode, zero-based page offset
    --root <PATH>        Project root to scan (default: current directory)
    --project <PATH>     Alias for --root (parity with context --project)
    --path <PATTERN>     Alias for --file (literal/regex path/suffix scope)
    --mode <NAME>        literal|regex|where-symbol|who-imports|dead|exported|discover
    --or                 Force legacy OR for multi-arg discovery (Foo|Bar|Baz)
    --symbol <PATTERN>   Search for symbols matching regex
    --file <PATTERN>     Literal/regex: scope to indexed path/suffix; discovery: file regex
    --similar <SYMBOL>   Find symbols with similar names (fuzzy)
    --dead               Only show dead/unused symbols
    --exported           Only show exported symbols
    --lang <LANG>        Filter by language (ts, rs, js, py, etc.)
    --limit <N>          Maximum results in this page/section
    --all                Emit every literal/where-symbol result
    --help, -h           Show this help message

INSTEAD OF PIPES:
    grep -c PAT F       -> loct find PAT --file F -c  (alias: --count-only)
    grep -l PAT ...     -> loct find PAT --paths-only
    sed -n 'A,Bp' F     -> loct body F:A-B
    grep PAT F          -> loct find PAT --file F
    grep -E PAT F       -> loct find PAT --file F --regex

    These are question-to-tool mappings, not identical grep semantics:
    default find matches identifier boundaries; --regex matches raw text.
    -c counts occurrences, not matching lines. --paths-only keeps the header,
    coverage and counters; each matching path appears once, without context.
    --limit/--offset page files in --paths-only mode. Use --all for every
    literal matching file; --json adds files/files_page for tooling.
    --paths-only and -c/--count-only are mutually exclusive.
    Regex --file scoping is supported. The `file scope:` receipt names the
    requested path, resolution status and matched indexed paths. Check
    resolved=true and indexed=true before interpreting an empty result;
    unresolved or ambiguous scope is not evidence of absence.

EXAMPLES (from the Loctree repository root):
    loct find parse_body_command
    loct find --discover parse_body_command
    loct find parse_body_command --where-symbol
    loct find parse_body_command -c
    loct find parse_body_command --paths-only
    loct find parse_body_command --paths-only --json
    loct find parse_body_command --file loctree-rs/src/cli/parser/analysis_commands.rs
    loct find parse_body_command --file loctree-rs/src/cli/parser/analysis_commands.rs --regex

OUTPUT (--discover):
    === Symbol Matches (10) ===
      src/auth.py:45 - export def login
    === Parameter Matches (34) ===
      src/auth.py:45 - request: Request in login()
    === Semantic Matches (5) ===
      loginUser (score: 0.85) in src/users.py

OUTPUT (default --json):
    {
      \"mode\": \"literal\",
      \"query\": \"utterance_id\",
      \"literal_matches\": { \"source\": \"literal\", \"files_matched\": 1,
        \"occurrences\": [ { \"file\": \"src/lib.rs\", \"line\": 12, ... } ] },
      \"fuzzy_suggestions\": [ { \"symbol\": \"utterance\", \"source\": \"fuzzy\", ... } ]
    }

RELATED COMMANDS:
    loct occurrences <ident>  Literal-only scan (same substrate as default find)
    loct dead              Find unused exports / dead code
    loct twins             Find duplicate exports and dead parrots
    loct slice <file>      Extract file dependencies
    loct query where-symbol  Find where a symbol is defined (same lookup as --where-symbol)";

pub(super) const OCCURRENCES_HELP: &str =
    "loct occurrences - Literal exact-identifier scan (exact identifier-boundary occurrences over the indexed universe; coverage stated per query)

USAGE:
    loct occurrences <IDENT> [OPTIONS]

DESCRIPTION:
    Walks source bytes of every file in the current snapshot and reports every
    identifier-boundary occurrence of <IDENT>. This provides exact
    identifier-boundary occurrences over the indexed universe (coverage stated per query)
    beneath 'find'. Literal inclusion does not depend on symbol extraction,
    so it sees locals buried inside large function bodies (e.g. 'let mut
    utterance_id' plus later 'utterance_id += 1') that symbol search can miss.

    Role metadata may use source AST and snapshot anchors. This qualified
    enrichment does not widen literal matching or turn fuzzy candidates into hits.

    Matching is token/identifier-boundary aware, not naive substring:
    searching 'id' will NOT match inside 'utterance_id' or 'valid'.

    Results are literal only. No fuzzy suggestions are promoted as primary
    results — a suggestion is not evidence. 'Not found' means no match in the
    stated snapshot scope; it is not proof about ignored, generated, unsupported,
    or otherwise unindexed files.

OPTIONS:
    --root <PATH>        Project root to scan (default: current directory)
    --project <PATH>     Alias for --root (parity with find and context)
    --exclude-tests      Exclude test hits
    --whole-token        Treat '-' as token-internal for stricter matching
    --group-by-file      Include a per-file occurrence rollup
    -c, --count-only      Return counters without occurrences (--slim alias)
    --paths-only         Unique matching paths, with coverage and counters
    --compact            Human output: terse path:line plus one context line
    --include-untracked  Scan git-untracked sources in-memory (no full rescan)
    --limit <N>          Maximum occurrences in this page
    --offset <N>         Zero-based offset for paged output
    --json               Emit JSON (file, line, column, matched_text, context, source)
    --help, -h           Show this help message

INSTEAD OF PIPES:
    grep -c IDENT ...   -> loct occurrences IDENT -c  (alias: --count-only)
    grep -l IDENT ...   -> loct occurrences IDENT --paths-only
    sed -n 'A,Bp' F     -> loct body F:A-B
    grep PAT F          -> loct find PAT --file F
    grep -E PAT F       -> loct find PAT --file F --regex

    -c counts identifier occurrences, not matching lines. When there are hits,
    --paths-only prints coverage and counters, then each matching path once.
    --limit/--offset page files instead of occurrences in --paths-only mode;
    --json adds files/files_page. --paths-only and -c are mutually exclusive.
    For a file-scoped query use find: regex --file scoping is supported.
    Its `file scope:` receipt names the requested/resolved/matched paths;
    check resolved=true and indexed=true. Unresolved or ambiguous scope
    is not evidence of absence. Literal queries use identifier boundaries;
    use find --regex when you need raw text pattern matching.

EXAMPLES (from the Loctree repository root):
    loct occurrences parse_body_command
    loct occurrences parse_body_command --json
    loct occurrences parse_body_command -c
    loct occurrences parse_body_command --paths-only
    loct occurrences parse_body_command --paths-only --json

OUTPUT (JSON):
    {
      \"query\": \"utterance_id\",
      \"source\": \"literal\",
      \"files_matched\": 1,
      \"occurrences\": [
        { \"file\": \"src/lib.rs\", \"line\": 12, \"column\": 13,
          \"matched_text\": \"utterance_id\", \"context\": \"...\",
          \"source\": \"literal\" }
      ]
    }

RELATED COMMANDS:
    loct find <ident>      Same literal truth surface with richer presentation
    loct find --discover X Broad AST/parameter/fuzzy candidate discovery
    loct query where-symbol  Find where a symbol is defined";

pub(super) const DEAD_HELP: &str = "loct dead - Detect unused exports / dead code

USAGE:
    loct dead [OPTIONS] [PATH]

DESCRIPTION:
    Detects unused exports with confidence levels and optional
    inclusion of tests/helpers. Integrates with quick wins.

OPTIONS:
    --confidence <lvl>   normal|high (default: normal)
    --top <N>            Limit results to top N (default: 20)
    --full, --all        Show all results (ignore --top limit)
    --with-tests         Include test files
    --with-helpers       Include helper files
    --root <DIR>         Select the scan root before applying the path filter
    --with-shadows       Detect shadow exports (same symbol, multiple files)
    --workspace-closed   Treat pub in library crates as crate-internal
    --help, -h           Show this help message

EXAMPLES:
    loct dead
    loct dead --confidence high
    loct dead --with-tests
    loct dead --with-shadows";

pub(super) const CYCLES_HELP: &str = "loct cycles - Detect circular import chains

USAGE:
    loct cycles [OPTIONS] [PATHS...]

DESCRIPTION:
    Detects circular dependencies in your import graph.
    Example: A -> B -> C -> A

    Cycles are structural coupling, not compiler/runtime verdicts.
    The analyzer does not compile or execute your project. Initialization
    order and value access may cause failures in some JS/TS/Python cycles;
    other cycles execute successfully. Review before refactoring.

OPTIONS:
    --path <PATTERN>     Filter to files matching pattern
    --help, -h           Show this help message

EXAMPLES:
    loct cycles                # Detect all cycles
    loct cycles src/           # Only analyze src/
    loct cycles --json         # JSON output for CI

RELATED COMMANDS:
    loct slice <file>       See what a file depends on
    loct query who-imports  Find reverse dependencies
    loct lint --fail        Run as CI check";

pub(super) const TRACE_HELP: &str = "loct trace - Trace a Tauri/IPC handler end-to-end

USAGE:
    loct trace <handler> [ROOTS...]
    loct trace --handler <handler> [ROOTS...]

DESCRIPTION:
    Investigates why a handler is missing/unused:
    - Backend definition (file, line, exposed name)
    - Frontend invoke() calls and plain mentions
    - Registration status in generate_handler![]
    - Verdict + suggestion to fix

OPTIONS:
    --help, -h           Show this help message

ARGUMENTS:
    <handler>            Handler name to trace (exposed or internal)
    [ROOTS...]           Root directories to scan (default: current directory)

EXAMPLES:
    loct trace toggle_assistant
    loct trace --handler toggle_assistant
    loct trace standard_command apps/desktop";

pub(super) const JQ_HELP: &str = "loct jq - Query snapshot with jq-style filters

USAGE:
    loct '<filter>' [OPTIONS]

DESCRIPTION:
    Execute jq-style filter expressions on the latest snapshot JSON.
    Automatically finds the most recent snapshot in the cache (override with LOCT_CACHE_DIR).

    The filter syntax follows jq conventions:
    - .metadata          Extract metadata field
    - .files[]           Iterate over files array
    - .files[0]          Get first file
    - .[\"key\"]         Access key with special characters

OPTIONS:
    -r, --raw-output         Output raw strings, not JSON
    -c, --compact-output     Compact JSON output (no pretty-printing)
    -e, --exit-status        Set exit code based on output (0 if truthy)
    --arg <name> <value>     Pass string variable to filter
    --argjson <name> <json>  Pass JSON variable to filter
    --snapshot <path>        Use specific snapshot file instead of latest
    --help, -h               Show this help message

EXAMPLES:
    loct '.metadata'                         # Extract metadata
    loct '.files | length'                   # Count files
    loct '.files[] | .path'                  # List file paths
    loct '.metadata.total_loc' -r            # Raw number output
    loct '.files[] | select(.lang == \"ts\")' -c
    loct '.files[] | select(.loc > 500)' -c

NOTE:
    This command requires jaq dependencies (enabled by default in the CLI build).";

pub(super) const COMMANDS_HELP: &str = "loct commands - Tauri FE<->BE handler coverage analysis

USAGE:
    loct commands [OPTIONS] [PATHS...]

DESCRIPTION:
    Analyzes Tauri command bridge contracts between frontend and backend.

    Detects:
    - Missing handlers: FE calls invoke('cmd') but no BE #[tauri::command]
    - Unused handlers: BE has #[tauri::command] but FE never calls it
    - Matched handlers: Both FE and BE exist (healthy)

OPTIONS:
    --name <PATTERN>     Filter to commands matching pattern
    --missing-only       Show only missing handlers
    --unused-only        Show only unused handlers
    --limit <N>          Maximum results to show
    --help, -h           Show this help message

EXAMPLES:
    loct commands                    # Full coverage report
    loct commands --missing-only     # Only missing handlers
    loct commands --json --missing   # JSON for CI

RELATED COMMANDS:
    loct events        Analyze Tauri event flow
    loct lint --tauri  Full Tauri contract validation";

pub(super) const EVENTS_HELP: &str = "loct events - Show event flow and issues

USAGE:
    loct events [OPTIONS] [PATHS...]

DESCRIPTION:
    Analyzes event emit/listen pairs, ghost events, and race conditions.

OPTIONS:
    --limit <N>         Maximum event groups across all output families
    --races             Enable race detection (async/await gaps)
    --no-duplicates     Hide duplicate sections in CLI output
    --no-dynamic-imports Hide dynamic import sections in CLI output
    --help, -h          Show this help message

EXAMPLES:
    loct events
    loct events --races";

pub(super) const ROUTES_HELP: &str =
    "loct routes - List Python FastAPI/Flask and narrow Rust Axum routes

USAGE:
    loct routes [OPTIONS] [PATHS...]

DESCRIPTION:
    Detects Python web routes from literal decorator text:
    - FastAPI: @app.get/post/put/delete/patch, @router.*, @api_router.*
    - Flask:   @app.route, @blueprint.route, .route(...)
    Dynamic expressions (a name computed at runtime) are not evaluated.
    Detects Rust Axum-style .route(\"/path\", get(handler)) registrations
    with a literal path and a bare method combinator/handler name.

LIMITS:
    Axum detection is regex-based, not all Rust routing. A method-chain such
    as get(a).post(b) reports only the first method; mounts, nesting and
    runtime registration are not resolved. TypeScript routing frameworks
    are unsupported. Zero rows are not proof that an application has no routes.

OPTIONS:
    --framework <NAME>   Filter by framework label (fastapi, flask, axum)
    --path <PATTERN>     Filter by route path substring
    --help, -h           Show this help message

EXAMPLES:
    loct routes
    loct routes --framework fastapi
    loct routes --framework axum
    loct routes --path /patients";

pub(super) const INFO_HELP: &str = "loct info - Show snapshot metadata and project info

USAGE:
    loct info [PATH]

DESCRIPTION:
    Prints snapshot metadata, detected stack, and analysis summary.
    The snapshot comes from the common freshness authority. The report labels
    a cached read, a source rebuild, and an ephemeral --include-ignored read
    separately. Info does not keep a private cache or a second scanner.

    Global flags apply, including --json, --fresh, --no-scan, --fail-stale,
    and --quiet. --fresh together with --no-scan or --fail-stale is refused.
    --no-scan or --fail-stale refuses a missing, stale, corrupt, or
    old-generation snapshot and does not write the cache.

ARGUMENTS:
    [PATH]     Project root (default: current directory)

OPTIONS:
    --help, -h          Show this help message

EXAMPLES:
    loct info
    loct info --json
    loct info --no-scan --fail-stale";

pub(super) const LINT_HELP: &str = "loct lint - Structural lint and policy checks

USAGE:
    loct lint [OPTIONS] [PATHS...]

DESCRIPTION:
    Runs structural linting: declarative graph policy rules (.loctree/policy.toml),
    entrypoints, handlers, and ghost events.
    Generic JS/TS/Rust syntax & style linting is delegated to oxlint / clippy.

OPTIONS:
    --policy <PATH>      Path to policy.toml (auto-loads .loctree/policy.toml if present)
    --entrypoints        List entrypoints
    --sarif              Emit SARIF
    --tauri              Apply Tauri presets
    --fail               Exit non-zero on error findings
    --no-duplicates      Hide duplicate sections in CLI output
    --no-dynamic-imports Hide dynamic import sections in CLI output
    --help, -h           Show this help message

EXAMPLES:
    loct lint
    loct lint --fail --sarif
    loct lint --policy .loctree/policy.toml --fail";

pub(super) const PIPELINES_HELP: &str = "loct pipelines - Pipeline summary (events/commands/risks)

USAGE:
    loct pipelines [PATHS...]

DESCRIPTION:
    Prints a concise pipeline summary (events, commands, risk buckets)
    using the current snapshot.

    Rust channel endpoints are a separate projection of that summary:
        loct pipelines --json
    That JSON object is the endpoint inventory (creation, send, or recv).
    `loct events --json` keeps event output: a bare array when only bridges
    are present, and an object envelope when symbol observations or --limit
    apply. That envelope may include channel counts. Endpoint rows stay here.
    The same projection is available from MCP `follow` pipelines.
    Scope is the selected root or path. A channel row is a source observation
    (creation, send, or recv), not proof of a live peer.

OPTIONS:
    --help, -h        Show this help message

EXAMPLES:
    loct pipelines
    loct pipelines .";

pub(super) const INSIGHTS_HELP: &str = "loct insights - AI insights summary

USAGE:
    loct insights [PATHS...]

DESCRIPTION:
    Emits the AI insight hints (huge files, cross-language stems, missing handlers).

OPTIONS:
    --help, -h        Show this help message

EXAMPLES:
    loct insights
    loct insights .";

pub(super) const MANIFESTS_HELP: &str = "loct manifests - Manifest summaries

USAGE:
    loct manifests [PATHS...]

DESCRIPTION:
    Prints manifest summaries from snapshot metadata (package.json, Cargo.toml, pyproject).

OPTIONS:
    --help, -h        Show this help message

EXAMPLES:
    loct manifests
    loct manifests .";

pub(super) const REPORT_HELP: &str = "loct report - Generate HTML report + cached artifacts

USAGE:
    loct report [OPTIONS] [PATHS...]

DESCRIPTION:
    Runs full analysis and writes the full HTML report plus cached artifacts
    such as findings.json, agent.json, analysis.json, and report.sarif.

OPTIONS:
    --output <FILE>      Output HTML path
    --serve              Serve report locally
    --port <N>           Port for --serve
    --editor <NAME>      Editor integration (code/cursor/windsurf/jetbrains)
    --help, -h           Show this help message

ENV:
    LOCT_OPEN_BROWSER    Set to 0/false/no to suppress browser auto-open
                         (handy for CI, scripts, e2e tests). Default: open.

EXAMPLES:
    loct report
    loct report --output report.html
    loct report --serve --port 4173";

pub(super) const FINDINGS_HELP: &str = "loct findings - Emit bounded findings summary or JSON
 
USAGE:
    loct findings [OPTIONS] [PATHS...]

DESCRIPTION:
    Runs the findings pipeline from the cached snapshot and prints a bounded
    human-readable summary (<4 KB) by default. Pass --json for the full
    findings.json payload, or --summary for the compact health/counts JSON
    payload in CI or scripts.

OPTIONS:
    --summary                Emit only the compact summary JSON payload
    --root, --project <PATH> Project root (alias pair; default: current directory)
    --json                   Emit the full findings artifact as JSON
    --help, -h               Show this help message

ARGUMENTS:
    [PATHS...]        Root directories to scan (default: current directory)

EXAMPLES:
    loct findings
    loct findings --json > findings.json
    loct findings --summary
    loct findings --project /path/to/repo --summary
    loct findings --summary | jq '.health_score'";

pub(super) const QUERY_HELP: &str = "loct query - Graph queries (who-imports, where-symbol, etc.)

USAGE:
    loct query <KIND> <TARGET> [OPTIONS]

DESCRIPTION:
    Query the import graph and symbol index for specific relationships.
    Targeted queries against the dependency graph built by 'loct scan'.

QUERY KINDS:
    who-imports <FILE>      Find all files that import the file (reverse deps)
    where-symbol <SYMBOL>   Find where a symbol is defined/exported (all matches by default; pass --limit N to cap)
    component-of <FILE>     Show which component/module contains the file
    swift-types <FILE>      Classify Swift type-position refs as resolved/external/unresolved

OPTIONS:
    --limit <N>             Cap returned matches for where-symbol (default: unlimited)
    --all                   Emit complete result set explicitly
    --root <PATH>           Project root to scan (default: current directory)
    --project <PATH>        Alias for --root
    --json                  Emit JSON output (global flag)
    --help, -h              Show this help message

EXAMPLES:
    loct query who-imports src/utils.ts       # What imports utils.ts?
    loct query where-symbol PatientRecord     # Where is it defined?
    loct query where-symbol Foo --limit 25    # Cap results explicitly
    loct query component-of src/ui/Button.tsx # What owns Button?
    loct query swift-types Sources/App/AppController.swift --json

RELATED COMMANDS:
    loct slice <file>           Show what a file depends on
    loct find --symbol <name>   Search for symbols by pattern
    loct dead                   Find symbols with 0 imports";

pub(super) const BODY_HELP: &str =
    "loct body - Show complete source for a symbol or indexed file range

USAGE:
    loct body <SYMBOL> [OPTIONS]
    loct body FILE:START-END [OPTIONS]

DESCRIPTION:
    Once `where-symbol` locates a symbol, `body` shows the actual source
    lines of its definition directly from indexed source.
    Body extraction is brace-balanced (Rust, TS/JS, C-family) with a
    fixed-window fallback for brace-less languages (e.g. Python). Output
    is complete by default; pass --max-lines or --max-chars to cap explicitly
    (lines >= 1 MiB require --max-chars or --no-limit).

    Already have line coordinates? FILE:START-END reads that inclusive,
    1-based range from an exact repository-relative indexed path, without
    symbol lookup. START and END must be positive, ordered and within EOF.
    A path outside the snapshot boundary is refused (indexed=false), even
    if it exists on disk: this is indexed-source access, not arbitrary cat.
    --max-lines still caps the range; JSON reports extent=range, total_lines
    for the requested range and truncated when the cap shortens it.
    A range already names its file; do not combine it with --file.

OPTIONS:
    --max-lines <N>   Explicitly cap source lines per body (default: unlimited)
    --max-chars <N>   Explicit Unicode character cap per returned body
    --no-limit        Allow full output, including lines of at least 1 MiB
                      (explicit --max-lines still applies)
    --json            Emit JSON (file, start/end line, language, source)
    --help, -h        Show this help message

INSTEAD OF PIPES:
    sed -n 'A,Bp' F     -> loct body F:A-B
    grep -c PAT F       -> loct find PAT --file F -c  (alias: --count-only)
    grep -l PAT ...     -> loct find PAT --paths-only
    grep PAT F          -> loct find PAT --file F
    grep -E PAT F       -> loct find PAT --file F --regex

    -c counts occurrences, not matching lines; literal find uses identifier
    boundaries. --paths-only lists unique paths with scope and counters.
    Regex --file scoping is supported: its `file scope:` receipt names the
    requested/resolved/matched paths. Check resolved=true and indexed=true;
    unresolved or ambiguous scope is not evidence of absence.

EXAMPLES (from the Loctree repository root):
    loct body parse_body_command
    loct body parse_body_command --max-lines 8
    loct body parse_body_range_target --json
    loct body loctree-rs/src/cli/parser/core.rs:5-14
    loct body loctree-rs/src/cli/parser/core.rs:1-20 --max-lines 4 --json

RELATED COMMANDS:
    loct query where-symbol <name>   Locate the symbol first
    loct slice <file>                Show what a file depends on";

pub(super) const IMPACT_HELP: &str = "loct impact - Analyze impact of modifying/removing a file

USAGE:
    loct impact <FILE> [OPTIONS]

DESCRIPTION:
    Shows \"what breaks if you modify or remove this file\" by traversing
    the reverse dependency graph. Finds direct and transitive consumers that
    are represented in the current snapshot graph.

    This is different from 'query who-imports':
    - who-imports: Finds direct importers only
    - impact: Traverses represented affected files (direct + transitive)

    Useful for:
    - Understanding change impact before refactoring
    - Identifying critical files (high fan-out)
    - Building deletion evidence before independent runtime/manifest checks

OPTIONS:
    --depth <N>          Limit traversal depth (default: unlimited)
    --root <PATH>        Project root (default: current directory)
    --project <PATH>     Alias for --root (same spelling as context/find)
    --json               Output as JSON for agent consumption
    --help, -h           Show this help message

ARGUMENTS:
    <FILE>               Path to the file to analyze (required)

EXAMPLES:
    loct impact src/utils.ts                # Full impact analysis
    loct impact src/api.ts --depth 2        # Limit to 2 levels deep
    loct impact lib/helpers.ts --json       # JSON output
    loct impact src/core.ts --root ./       # Specify project root

OUTPUT FORMAT:
    Direct consumers (5 files):
      src/app.ts (import)
      src/lib.ts (import)
      ...

    Transitive impact (23 files total):
      [depth 2] src/page.tsx (import)
      ...

    Warning: Removing this file would break 28 represented files (max depth: 3)

    A zero-consumer result is not by itself permission to delete: manifests,
    generated wiring, reflection, dynamic loading, and unsupported languages
    may sit outside the dependency graph.";

pub(super) const DIFF_HELP: &str = "loct diff - Compare snapshots between branches/commits

USAGE:
    loct diff --since <SNAPSHOT> [--to <SNAPSHOT>] [OPTIONS]

DESCRIPTION:
    Compares two code snapshots and shows semantic differences.

    Unlike git diff (line changes), this shows structural changes:
    - New/removed files and symbols
    - Import graph changes
    - New dead code introduced (regressions)
    - New circular dependencies

OPTIONS:
    --with-aicx          Include historical decisions and their code impact
    --aicx-project NAME  Scope historical search to owner/repo
    --since <SNAPSHOT>   Base Git ref or snapshot path (required)
    --to <SNAPSHOT>      Target Git ref or snapshot path (default: fresh working tree)
    --auto-scan-base     Compatibility flag; Git refs are scanned automatically
    --changed-files      Show changed files to --to or the working tree
    --problems-only      Show only regressions (new dead code, new cycles)
    --help, -h           Show this help message

EXAMPLES:
    loct diff --since main                    # Compare main to working tree
    loct diff --since HEAD~1                  # Compare to previous commit
    loct diff --since main --changed-files    # Summarize changed files only
    loct diff --since main --auto-scan-base   # Auto-scan main branch
    loct diff --since v1.0.0 --to v2.0.0      # Compare two tags

RELATED COMMANDS:
    loct scan             Run scan to create snapshot
    loct auto --full-scan Force full rescan";

pub(super) const TAGMAP_HELP: &str = "loct tagmap - Unified search around a keyword

USAGE:
    loct tagmap <KEYWORD> [OPTIONS]

DESCRIPTION:
    Aggregates three analyses into one view:
    1. FILES:  All files with keyword in path or name
    2. FACTS:  Indexed exports, imports, and symbol usages matching the keyword
    3. DEAD:   Dead exports related to the keyword

    Perfect for understanding everything about a domain/feature at once.

OPTIONS:
    --include-tests    Include test files in analysis
    --limit <N>        Maximum results per section (default: unlimited)
    --json             Output as JSON for AI tools
    --help, -h         Show this help message

ARGUMENTS:
    <KEYWORD>          Keyword to search for (required)

EXAMPLES:
    loct tagmap patient           # Everything about 'patient' feature
    loct tagmap auth              # Auth-related files, facts, dead code
    loct tagmap message --json    # JSON output for AI processing
    loct tagmap api --limit 10    # Limit results

OUTPUT FORMAT:
    === TAGMAP: 'patient' ===

    FILES MATCHING KEYWORD (12):
      src/features/patients/PatientsList.tsx
      src/hooks/usePatient.ts
      ...

    INDEXED FACTS MATCHING KEYWORD (8):
      export PatientList in src/features/patients/PatientsList.tsx:12
      ...

    DEAD EXPORTS (3):
      oldPatientHandler in src/api/patients.ts
      PatientV1 in src/types/patient.ts
      ...

RELATED COMMANDS:
    loct twins --subsystems Subsystem twin analysis
    loct dead               All dead exports
    loct find <query>       Symbol/file search
    loct focus <dir>        Directory-level context";

pub(super) const TWINS_HELP: &str =
    "loct twins - Find dead parrots (0 imports) and duplicate exports

USAGE:
    loct twins [OPTIONS] [PATH]

DESCRIPTION:
    Detects semantic issues in your export/import graph:

    Dead Parrots:   Exports with 0 imports anywhere in the codebase
                    (Monty Python reference - code that looks alive but isn't used)

    Exact Twins:    Same symbol name exported from multiple files
                    (can cause import confusion)

    Barrel Chaos:   Re-export anti-patterns
                    (missing index.ts, deep re-export chains)

    This is a code smell detector - findings are hints, not verdicts.

OPTIONS:
    --path <DIR>           Root directory to analyze
    --limit <N>            Maximum findings across all output families
    --offset <N>           Skip N findings in the same global census (default: 0)
    --class <CSV>          Filter twin classes; routes excluded, other families retained
    --dead-only            Show only dead parrots (0 imports)
    --include-tests        Include test files (excluded by default)
    --include-suppressed   Show suppressed findings too
    --help, -h             Show this help message

PAGINATION:
    Order: class-ranked exact twins, routes, dead parrots, then barrel families.
    Text shows up to 20 groups by default. Use --all to remove the cap.
    JSON includes all eligible findings after --offset unless --limit is set.
    --limit 0 emits no findings; has_more reports whether eligible findings remain.
    When --limit omits dead parrots from the current page, output reports the
    omitted count rather than claiming zero dead parrots.
    JSON page.total is the filtered census; summary counts remain detection totals.
    Nested arrays are capped independently by --limit with *_total, *_omitted and
    *_truncated metadata; page.nested_items_omitted counts omitted nested entries.
    follow twins uses the same budget and order, excluding dead parrots.

EXAMPLES:
    loct twins                    # Full analysis
    loct twins --dead-only        # Only exports with 0 imports
    loct twins src/               # Analyze specific directory
    loct twins --include-tests    # Include test files
    loct twins --include-suppressed  # Include suppressed items

SUPPRESSION:
    Mark findings as false positives (they won't show in subsequent runs):
    loct suppress twins <symbol>              # Suppress a twin
    loct suppress twins <symbol> --file <f>   # Suppress only in specific file
    loct suppress --list                      # Show all suppressions
    loct suppress --clear                     # Clear all suppressions

RELATED COMMANDS:
    loct dead              Detailed dead code analysis
    loct suppress          Manage false positive suppressions
    loct find --dead       Search for specific dead symbols";

pub(super) const DIST_HELP: &str = "loct dist - Verify tree-shaking from production source maps

USAGE:
    loct dist --src <DIR> --source-map <PATH> [--source-map <PATH> ...] [--report <PATH>]

DESCRIPTION:
    Simple mental model:
    - Point loct at the source directory you own
    - Point it at one or more production source maps or a dist/ directory
    - loct builds a chunk matrix and ranks suspicious runtime classes

    Candidate classes:
    - dead_in_all_chunks
    - boot_path_only
    - feature_local
    - fake_lazy
    - verify_first

    loct uses symbol or line evidence when a source map exposes it.
    If a map does not, it falls back to file-level chunk coverage for that map.
    The standard artifact set under `.loctree/` is refreshed as part of the run,
    so bundle intelligence also lands in report.html, findings.json, agent.json,
    and manifest.json.

OPTIONS:
    --src <DIR>              Source directory to scan once (e.g., src/)
    --source-map <PATH>      Production source map or directory to compare against
                             Repeat for multi-entry or multi-bundle builds
    --report <PATH>          Write the raw dist JSON result to a file
    --help, -h               Show this help message

EXAMPLES:
    loct dist --src src/ --source-map dist/main.js.map
    loct dist --src src/ --source-map dist/
    loct dist --src src/ --source-map dist/app.js.map --source-map dist/admin.js.map
    loct dist --src src/ --source-map dist/main.js.map --report .loctree/dist-report.json

OUTPUT:
    Default stdout: human summary
    Add --json: machine-readable stdout
    Add --report: save the JSON result to disk

JSON adds chunk summaries, candidate counts, and ranked candidates while keeping
the existing dead export fields stable.";

pub(super) const COVERAGE_HELP: &str =
    "loct coverage - Analyze test coverage gaps (structural coverage)

USAGE:
    loct coverage [OPTIONS] [PATHS...]

DESCRIPTION:
    Performs structural test coverage analysis by cross-referencing:
    - Frontend invoke/emit calls (what the app uses)
    - Backend handlers and events (what the app exposes)
    - Test file imports (what tests actually cover)

    Unlike line coverage tools, this shows:
    - Which handlers have no corresponding tests
    - Which events are emitted but never tested
    - Which exports are tested but never used in production

    The --tests ratio counts callable exports (function/method/def/func) with
    test-import evidence. Rust inline-test references receive heuristic credit;
    no test execution is measured. Types, constants, reexports, externs and
    noncallable properties are excluded. With no eligible exports the legacy
    percentage remains 0.0; that does not establish zero runtime coverage.

OPTIONS:
    --handlers            Only show handler gaps (skip events/exports)
    --events              Only show event gaps (skip handlers/exports)
    --tests               Show structural test coverage report
    --gaps                Show coverage gap analysis (default)
    --min-severity <LVL>  Filter by minimum severity: critical, high, medium, low
    --json                Output as JSON for programmatic use
    --help, -h            Show this help message

ARGUMENTS:
    [PATHS...]            Root directories to scan (default: current directory)

EXAMPLES:
    loct coverage                          # Show all coverage gaps
    loct coverage --handlers              # Focus on untested handlers
    loct coverage --tests                 # Structural test coverage
    loct coverage --min-severity high      # Only critical/high issues
    loct coverage --json                   # Machine-readable output

OUTPUT:
    Groups findings by severity:
    - CRITICAL: Handlers without any test (used in production!)
    - HIGH: Events emitted but never tested
    - MEDIUM: Exports without test imports
    - LOW: Tests that import unused code

    Each gap shows the source location and usage context.
    JSON: default gaps is a list; --tests is a structural report;
    --tests --gaps combines named tests/gaps/excluded_artifacts containers.";

pub(super) const SUPPRESS_HELP: &str = "loct suppress - Mark findings as false positives

USAGE:
    loct suppress <type> <symbol> [OPTIONS]
    loct suppress --list
    loct suppress --clear

DESCRIPTION:
    Manages false positive suppressions so reviewed findings don't appear
    in subsequent runs. Suppressions are stored in .loctree/suppressions.toml.

    Use this when you've reviewed a finding and determined it's intentional:
    - FE/BE type mirrors (same type defined in TypeScript and Rust)
    - Intentional re-exports for public APIs
    - Entry points that appear 'dead' but are used externally

TYPES:
    twins          Exact twin (same symbol in multiple files)
    dead_parrot    Dead parrot (export with 0 imports)
    dead_export    Dead export (unused export)
    circular       Circular import

OPTIONS:
    --file <PATH>      Only suppress in specific file (default: all files)
    --reason <TEXT>    Document why this is a false positive
    --list             Show all current suppressions
    --clear            Remove all suppressions
    --help, -h         Show this help message

EXAMPLES:
    loct suppress twins Message              # Suppress 'Message' twin everywhere
    loct suppress twins Message --file src/types.ts  # Only in specific file
    loct suppress dead_parrot unusedHelper --reason 'Used via dynamic import'
    loct suppress --list                     # View all suppressions
    loct suppress --clear                    # Reset suppressions

STORAGE:
    Suppressions are stored in .loctree/suppressions.toml
    Commit this file to share suppressions with your team.

RELATED COMMANDS:
    loct twins         Find twins and dead parrots (--include-suppressed to show all)
    loct dead          Find unused exports
    loct findings      Canonical findings artifact";

pub(super) const SUPPRESSIONS_HELP: &str = "loct suppressions - Source-side silencer inventory

USAGE:
    loct suppressions [OPTIONS] [ROOT]

DESCRIPTION:
    Surfaces every source-side silencer in the repo as a structured report:
    #[allow(...)] / #[expect(...)] (Rust), #[ignore] test attrs, unsafe { }
    blocks (with Rust 2024 env-var boilerplate triaged separately),
    // nosemgrep, @ts-ignore / @ts-expect-error / @ts-nocheck,
    eslint-disable, # noqa, # type: ignore, # pylint: disable, # mypy:,
    # shellcheck disable.

    Distinct from `loct suppress` (which manages loctree's OWN finding-
    suppression file at .loctree/suppressions.toml). This command detects
    silencers engineers left in code to mute external linters/checkers.

    Literal matching only. The command does not classify suppressions by intent.

OPTIONS:
    --type <KIND>        Filter to one kind (repeatable). Tokens:
                           allow, dead-code, nosemgrep, ts-ignore,
                           ts-expect-error, ts-nocheck, eslint-disable,
                           noqa, type-ignore, pylint-disable,
                           mypy-ignore, shellcheck, unsafe,
                           unsafe-env-var, ignore
    --summary            Count-per-kind table (default if no other mode)
    --json               Emit structured JSON (one record per occurrence)
    --include-fixtures   Include paths normally excluded by .semgrepignore
    --help, -h           Show this help message

ARGUMENTS:
    [ROOT]               Project root to scan (default: current directory)

EXAMPLES:
    loct suppressions                          # Summary table
    loct suppressions --type nosemgrep         # Only nosemgrep matches
    loct suppressions --type unsafe-env-var    # Rust 2024 env-var boilerplate
    loct suppressions --type unsafe            # Real unsafe blocks only
    loct suppressions --type dead-code --json  # Forgotten gems, JSON
    loct suppressions --type allow --type ignore  # Multiple filters (OR)

OUTPUT (--summary, default):
    Suppression inventory — <repo> (after .semgrepignore)
      nosemgrep            : 8 (3 files)
      dead-code            : 9 (5 files)   <- forgotten gems
      allow                : 6 (4 files)
      ignore               : 2 (2 files)
      unsafe-env-var       : 46 (Rust 2024 boilerplate)
      unsafe               : 5 (3 files)
      ...
    Total: 76 silencers across 17 files.

OUTPUT (--json):
    [
      { \"kind\": \"nosemgrep\", \"file\": \"src/lib.rs\", \"line\": 42,
        \"snippet\": \"// nosemgrep: rust.actix.path-traversal\",
        \"rule_id\": \"rust.actix.path-traversal\" },
      ...
    ]

RELATED COMMANDS:
    loct suppress       Manage loctree's own finding-suppression file
                          (.loctree/suppressions.toml). Different concept,
                          similar name — see `loct suppressions --help`.";

pub(super) const FOCUS_HELP: &str = "loct focus - Extract holographic context for a directory

USAGE:
    loct focus <DIRECTORY> [OPTIONS]

DESCRIPTION:
    Like 'slice' but for directories. Extracts a holographic view of a directory:

    Core:       Indexed files within the target directory
    Internal:   Import edges between files inside the directory
    Deps:       External files imported by core (outside the directory)
    Consumers:  Files outside the directory that import core files

    Perfect for understanding feature modules like 'src/features/settings/'.

OPTIONS:
    --consumers, -c    Include files that import from this directory (default)
    --include-locals   Include local symbols alongside exports
    --no-consumers     Hide files that import from this directory
    --depth <N>        Maximum depth for external dependency traversal
    --root <PATH>      Project root (default: current directory)
    --json             Output as JSON for agent consumption
    --help, -h         Show this help message

ARGUMENTS:
    <DIRECTORY>        Path to the directory to analyze (required)

EXAMPLES:
    loct focus src/features/settings/           # Focus + deps + consumers
    loct focus src/components/ --no-consumers   # Dependency-only view
    loct focus lib/utils/ --depth 1             # Limit external dep depth
    loct focus src/api/ --json                  # JSON output for AI tools

OUTPUT FORMAT:
    Focus: src/features/settings/

    Core (12 files, 2,340 LOC):
      src/features/settings/index.ts
      src/features/settings/SettingsList.tsx
      ...

    Internal edges: 18 imports within directory

    External Deps (8 files, 890 LOC):
      [d1] src/components/Button.tsx
      ...

    Consumers (3 files, 450 LOC):
      src/App.tsx
      ...

    Total: 23 files, 3,680 LOC

RELATED COMMANDS:
    loct slice <file>       Extract context for a single file
    loct impact <file>      Show what breaks if you change a file
    loct twins --subsystems Detect subsystem split-brains across domain buckets";

pub(super) const HOTSPOTS_HELP: &str = "loct hotspots - Static dependency degree by file

USAGE:
    loct hotspots [OPTIONS]

DESCRIPTION:
    Ranks indexed files by incoming dependency degree, descending, then path.
    In-degree counts distinct known-file source neighbors; out-degree counts
    distinct known-file target neighbors. All snapshot edge kinds participate
    (imports, modules, re-exports, calls, etc.); repeated (from,to) pairs count once.
    Both endpoints must be known files in the static indexed snapshot.

    CORE (10+), SHARED (3-9), PERIPHERAL (1-2), LEAF (0) are incoming degree
    bands, not architectural roles. High degree suggests inspecting impact/follow.
    A zero/low-degree file can still be an important external or runtime entry point.
    Degree is not a runtime call count, hot path, performance score, dead-code
    proof or safety certificate for refactoring.

OPTIONS:
    --min <N>              Minimum incoming degree (default: 0, includes zero)
    --limit <N>            Maximum files to show (default: 50)
    --leaves               Only zero incoming degree; overrides --min
    --coupling             Include outgoing degree in text (JSON always has both)
    --root <PATH>          Project root (default: current directory)
    --json                 Output path, in_degree, out_degree, loc and category
    --help, -h             Show this help message

EXAMPLES:
    loct hotspots                    # Top 50 by incoming degree, including zero
    loct hotspots --limit 20         # Top 20 only
    loct hotspots --leaves           # Zero known incoming neighbors
    loct hotspots --coupling         # Incoming and outgoing degree
    loct hotspots --min 5            # At least 5 distinct incoming neighbors
    loct hotspots --json             # Same rows and degree bands as text

OUTPUT FORMAT:
    Dependency Hotspots (42 files analyzed)
    CORE (10+ incoming neighbors):
      [32] src/utils/helpers.ts
    With --coupling:
      [in:32 out:3] src/utils/helpers.ts

RELATED COMMANDS:
    loct impact <file>      Inspect indexed dependents before modifying a file
    loct follow hotspots   Inspect dependency neighborhoods
    loct focus <dir>        Extract context for a directory";

pub(super) const LAYOUTMAP_HELP: &str = "loct layoutmap - Analyze CSS layout properties

USAGE:
    loct layoutmap [OPTIONS]

DESCRIPTION:
    Extracts and analyzes layout-related CSS properties from your codebase:

    Z-INDEX:    Shows all z-index values across CSS/SCSS files, sorted by value.
                Helps identify layering conflicts and understand UI stacking.

    POSITION:   Lists sticky/fixed positioned elements.
                Useful for understanding what elements persist during scroll.

    DISPLAY:    Identifies grid/flex layouts and their locations.
                Maps out the layout architecture of your components.

OPTIONS:
    --zindex-only          Show only z-index values
    --sticky-only          Show only sticky/fixed position elements
    --grid-only            Show only grid/flex layouts
    --min-zindex <N>       Filter z-index values >= N (default: show all)
    --exclude <PATTERN>    Exclude paths matching glob (can be repeated)
    --root <PATH>          Project root (default: current directory)
    --json                 Output as JSON for agent consumption
    --help, -h             Show this help message

EXAMPLES:
    loct layoutmap                  # Full CSS layout analysis
    loct layoutmap --zindex-only    # Only z-index hierarchy
    loct layoutmap --sticky-only    # Only sticky/fixed elements
    loct layoutmap --min-zindex 100 # High z-index values (likely overlays)
    loct layoutmap --exclude .obsidian --exclude prototype  # Skip dirs
    loct layoutmap --json           # JSON output for AI tools

OUTPUT FORMAT:
    Z-INDEX HIERARCHY:
      [9999] src/components/Modal.css:15       .modal-overlay
      [1000] src/components/Toast.css:8        .toast-container
      [ 100] src/components/Dropdown.css:23    .dropdown-menu
      [  10] src/components/Header.css:5       .header

    STICKY/FIXED ELEMENTS:
      [fixed]  src/components/Header.css:12    .header
      [sticky] src/components/Sidebar.css:5    .sidebar-nav

    GRID/FLEX LAYOUTS:
      [grid]   src/layouts/Dashboard.css:8     .dashboard-grid
      [flex]   src/components/Card.css:3       .card-content

RELATED COMMANDS:
    loct twins --subsystems Detect subsystem split-brains across domain buckets
    loct find <pattern>     Search for CSS selectors or properties";

pub(super) const HEALTH_HELP: &str = "loct health - Quick health check summary

USAGE:
    loct health [OPTIONS] [PATHS...]

DESCRIPTION:
    One-shot summary that aggregates dead/twins/cycles — no additional detectors.

    Sources:
    - Cycles: Circular import count (hard vs structural)
    - Dead: Unused exports (high confidence count)
    - Twins: Duplicate symbol names across files

    Use this as a quick sanity check before commits or in CI.
    Run individual commands for detailed analysis.

OPTIONS:
    --include-tests    Include test files in analysis (default: false)
    --json             Output as JSON for programmatic use
    --help, -h         Show this help message

ARGUMENTS:
    [PATHS...]         Root directories to scan (default: current directory)

EXAMPLES:
    loct health                    # Quick health summary
    loct health --include-tests    # Include test files
    loct health src/               # Analyze specific directory
    loct health --json             # Machine-readable output

OUTPUT FORMAT:
    Health Check Summary

    Cycles:      3 total (2 hard, 1 structural)
    Dead:        6 high confidence, 24 low
    Twins:       2 duplicate symbol groups

    Run `loct cycles`, `loct dead`, `loct twins` for details.

RELATED COMMANDS:
    loct cycles    Detailed circular import analysis
    loct dead      Detailed dead export analysis
    loct twins     Duplicate export analysis
    loct findings  Canonical findings artifact";

pub(super) const AUDIT_HELP: &str = "loct audit - Full codebase audit with actionable findings

USAGE:
    loct audit [OPTIONS] [PATHS...]

DESCRIPTION:
    Report that aggregates dead/twins/cycles — no additional detectors.
    Comprehensive analysis combining existing structural checks into one report.
    Perfect for getting a complete picture of codebase health on day one.

    Includes:
    - Cycles: Circular imports (hard + structural)
    - Dead exports: Unused code with 0 imports
    - Twins: Same symbol exported from multiple files
    - Orphan files: Files with 0 importers (not entry points)
    - Shadow exports: Consolidation candidates
    - Crowds: Files with similar dependency patterns

    Each finding includes actionable suggestions for cleanup.

OPTIONS:
    --include-tests    Include test files in analysis (default: false)
    --todos            Save an actionable todo checklist instead of the full audit report
    --limit <N>        Intentionally truncate each section to N items (JSON marks omissions)
    --no-open          Save report without opening it automatically
    --json             Output as JSON for programmatic use
    --help, -h         Show this help message

ARGUMENTS:
    [PATHS...]         Root directories to scan (default: current directory)

EXAMPLES:
    loct audit                     # Full audit of current directory
    loct audit --include-tests     # Include test files
    loct audit src/                # Audit specific directory
    loct audit --todos             # Save a focused cleanup checklist
    loct audit --limit 25          # Intentionally trim each section
    loct audit --json              # Machine-readable output for CI

OUTPUT FORMAT:
    Markdown report saved to the loct cache artifacts directory.
    Terminal output shows a short summary plus the saved report path.
    JSON output is full by default; when --limit is set, each section includes
    explicit truncated/omitted metadata.

    Full Codebase Audit

    CYCLES (3 total)
      2 hard cycles (breaking)
      1 structural cycle

    DEAD EXPORTS (12 total)
      6 high confidence
      6 low confidence

    TWINS (2 groups)
      useAuth exported from 2 files
      formatDate exported from 3 files

    ORPHAN FILES (4 files, 1,200 LOC)
      src/legacy/old-utils.ts (450 LOC)
      src/deprecated/helper.ts (320 LOC)
      ...

    SHADOW EXPORTS (1)
      store exported by 2 files, 1 dead

    CROWDS (2 clusters)
      API handlers: 5 similar files
      Form components: 3 similar files

    ----------------------
    Total: 22 findings to review
    Run individual commands for details.

RELATED COMMANDS:
    loct health    Quick summary (cycles + dead + twins only)
    loct findings  Canonical findings artifact
    loct cycles    Detailed cycle analysis
    loct dead      Detailed dead export analysis";

pub(super) const DOCTOR_HELP: &str = "loct doctor - Operator-facing trust diagnostics

USAGE:
    loct doctor [OPTIONS]

DESCRIPTION:
    Inspect cached project identities and provide the stable command surface
    for snapshot scope validation and cache cleanup.

OPTIONS:
    --list                 List all cached projects (default if no mode is selected)
    --cache                Inspect cache identity and latest scan metadata
    --scope                Validate snapshot scope
    --fix                  Purge scope-mismatched cache entries and clean stale
                           in-tree `.loctree/context-atlas` files (interactive)
    --yes                  Skip interactive confirmation for --fix
    --json                 Emit JSON report with schema_version = \"1.2\"
    --project PATH         Limit diagnostics to one project path
    --help, -h             Show this help message

EXAMPLES:
    loct doctor
    loct doctor --cache
    loct doctor --scope --project /path/to/repo
    loct doctor --cache --scope --json

OUTPUT FORMAT:
    Cached projects (N total)
    project_id | canonical_root | branch@commit | last_scan

RELATED COMMANDS:
    loct cache list      Deprecated; prefer loct doctor --list
    loct info            Show snapshot metadata for the current project";

pub(super) const PLAN_HELP: &str =
    "loct plan - Experimental path-heuristic refactoring preview (not proof of safety)

USAGE:
    loct plan [OPTIONS] [PATHS...]
    loct p [OPTIONS] [PATHS...]

DESCRIPTION:
    Analyzes module coupling and suggests a refactoring plan.
    Infers architectural layers (UI, App, Kernel, Infra) using path heuristics and suggests
    file moves ordered by risk level (LOW first).
    Generated moves and risk labels are not proof of safe refactoring.
    Generated destinations can collide, including manifests and package entrypoints.
    Do not execute generated scripts as-is. Review each destination, ownership,
    runtime contracts and tests before applying any move.

    The plan includes:
    - Layer detection via path heuristics
    - Risk scoring based on consumer count and file size
    - Cyclic dependency warnings
    - Re-export shim generation for backward compatibility

OPTIONS:
    --target-layout <SPEC>   Custom layer mapping (e.g., \"core=src/kernel,ui=src/views\")
    --markdown               Output as markdown (default)
    --json                   Output as JSON
    --script                 Output as executable shell script
    --all                    Generate all formats (.md, .json, .sh)
    --output, -o <PATH>      Output file path (without extension for --all)
    --no-open                Don't auto-open the generated report
    --include-tests          Include test files in analysis
    --min-coupling <N>       Minimum coupling score to include (0.0-1.0)
    --max-module-size <N>    Maximum module LOC before suggesting split
    --help, -h               Show this help message

ARGUMENTS:
    [PATHS...]               Directory/directories to analyze (default: current directory)

EXAMPLES:
    loct plan                          # Analyze current directory
    loct plan src/features             # Analyze specific directory
    loct plan src app                  # Analyze multiple targets
    loct plan --all -o refactor-2026   # Generate all formats
    loct plan --json                   # Output JSON to stdout
    loct plan --script > migrate.sh    # Generate executable script

OUTPUT FORMATS:

    Markdown (default):
    - Summary with file counts and risk breakdown
    - Layer distribution before/after
    - Phased execution plan (LOW -> MEDIUM -> HIGH risk)
    - Git commands for each phase
    - Shim generation instructions

    Shell Script (--script):
    - Executable bash script with phases
    - Dry-run support: ./migrate.sh --dry
    - Phase selection: ./migrate.sh 1

    JSON (--json):
    - Full RefactorPlan structure
    - Moves, shims, cyclic groups, stats

LAYER DETECTION:
    UI       components/, views/, pages/, ui/, widgets/
    App      hooks/, services/, stores/, state/, providers/
    Kernel   core/, domain/, models/, entities/, business/
    Infra    utils/, helpers/, lib/, adapters/, api/
    Test     tests/, __tests__/, .test., .spec.

RISK LEVELS:
    LOW      Few consumers (<5), small file (<200 LOC), not in cycle
    MEDIUM   Moderate consumers (5-10), medium file (200-500 LOC)
    HIGH     Many consumers (>10), large file (>500 LOC), or in cycle

RELATED COMMANDS:
    loct impact <file>   What breaks if you modify this file
    loct focus <dir>     Holographic context for a directory
    loct cycles          Detect circular imports
    loct audit           Full codebase audit";

pub(super) const HELP_HELP: &str = "loct help - Show help without executing command behavior

USAGE:
    loct help [COMMAND]
    loct <COMMAND> --help
    loct help --full
    loct help --legacy

DESCRIPTION:
    Live commands and their aliases share topic help. Retired sniff/zombie
    topics exit nonzero with a migration to loct findings; they are not analyzers.
    jq is a help-only topic for quoted filter expressions.

OPTIONS:
    --full             Show every live command and scope/migration boundaries
    --legacy           Show legacy flag migrations
    --help, -h         Show this help message";

pub(super) const PRUNE_OLD_ARTIFACTS_HELP: &str =
    "loct prune-old-artifacts - Prune old per-branch snapshot artifacts

USAGE:
    loct prune-old-artifacts [PATH] [OPTIONS]

OPTIONS:
    --root <PATH>      Project root to scan (default: current directory)
    --keep <N>         Keep N newest per-branch snapshots per `.loctree/` (default: 3; 0 prunes all)
    --include-sub      Also walk into sub-`.loctree/` dirs (e.g. `src-tauri/.loctree/`)
    --apply            Actually delete files (default: dry-run preview)
    --help, -h         Show this help message without scanning or deleting

EXAMPLES:
    loct prune-old-artifacts                       # Dry-run preview, root only
    loct prune-old-artifacts --apply               # Actually delete in root .loctree/
    loct prune-old-artifacts --include-sub         # Preview including sub-projects
    loct prune-old-artifacts --include-sub --apply # Full sweep, hard apply
    loct prune-old-artifacts --keep 5 --apply      # Keep 5 newest per dir

SAFETY:
    Child symlinks/reparse points are skipped, including `.loctree/` and snapshots.
    The explicit root may be an alias; all targets stay under its canonical path.
    Candidates are branch@hex-commit dirs with regular snapshot.json, or historical
    branch-only dirs whose snapshot metadata.git_scan_id matches the directory.
    The latest mirror, flat snapshots and unrelated marker files are preserved.
    Incomplete inventory or deletion failures exit nonzero; failures may be partial.
    Targets are rechecked before deletion. Concurrent path replacement between the
    checks and filesystem calls remains a race; avoid concurrent tree changes.";

pub(super) const CACHE_HELP: &str = "loct cache - Manage snapshot cache

USAGE:
    loct cache <SUBCOMMAND> [OPTIONS]

DESCRIPTION:
    List and clean snapshot caches. Each project gets a cached snapshot
    in the global cache directory (~/Library/Caches/loctree/ on macOS,
    $XDG_CACHE_HOME/loctree/ on Linux). Incomplete inventories and size
    walks are reported as lower bounds.

SUBCOMMANDS:
    list                   List cached buckets grouped by repo, path, size, and scan metadata
    stats                  Show global cache store breakdown (projects, checkouts, blobs)
    clean                  Remove cached snapshots
    prune|gc|clear-stale   Alias for clean, intended for quota/ENOSPC recovery

CLEAN OPTIONS:
    --all                  Target all global cache stores (projects, checkouts, blobs);
                           may be combined with --older-than or --max-size
    --project <DIR>        Only clean cache for a specific project
    --older-than <DAYS>d   Only remove entries older than N days (e.g., 7d, 30d)
    --max-size <SIZE>      Cap cache size across projects, checkouts, blobs, and objects.
                           Keeps the newest indexes that fit. Sizes are decimal
                           (1KB = 1000 bytes, 1MB = 1000KB, 1GB = 1000MB);
                           e.g., 1GB, 500MB, 250M, or a plain byte count.
                           Without --older-than, an unreachable budget removes
                           every available index and reports what remains.
                           Measures again after removal to verify the budget.
                           Fails if inventory, recency, or size is incomplete,
                           or if a bucket lock cannot be acquired while a
                           concurrent scan/write holds the snapshot cache lock
    --force, -f            Skip confirmation prompt

EXAMPLES:
    loct cache list                        # Show grouped cached buckets
    loct cache clean --all                 # Preview removal of every bucket
    loct cache clean --all --force         # Remove every bucket
    loct cache clean --project .           # Clean cache for current project
    loct cache clean --older-than 30d      # Remove entries older than 30 days
    loct cache prune --max-size 1GB --force # Agent-safe ENOSPC recovery";

pub(super) const ENV_TRUTH_HELP: &str = "loct env-truth - Audit env declaration drift

USAGE:
    loct env-truth [OPTIONS] [PATHS...]

DESCRIPTION:
    Surfaces every env-variable declaration site (dotenv, dockerfile,
    docker-compose, k8s manifests, helm values, GitHub Actions, npm
    scripts, sops-encrypted markers) and cross-references the read side
    recorded in the snapshot (`semantic_facts.env_contracts`). Emits
    drift warnings (stale-overrides-fresh, multi-source-mismatch,
    orphan-code-reference, sealed-suspected-stale) and blocks pipelines
    via `--fail-on`.

    Encrypted/sealed payloads are surfaced by **format markers only** —
    SealedSecret / SOPS / `ENC[AES256_GCM,...]` blobs are NEVER decoded,
    even when local keys could in principle do it.

OPTIONS:
    --json                       Emit JSON manifest (default is Markdown)
    --md, --markdown             Emit Markdown explicitly (default)
    --all                        Full per-declaration dump (default: Top-problems view)
    --hashes, --show-hashes      Legacy flag. Value hashes are always withheld.
    --name <NAME>                Deep-dive on a single env var
    --no-orphans                 Suppress orphan code references
    --include-orphans            Include orphan code references (default)
    --stale-threshold-days <N>   Days before stale-overrides-fresh fires (default: 7)
    --paths <P1,P2,...>          Restrict scan to listed paths (e.g. k8s/,deploy/)
    --fail-on <KIND>             CI gate; exit 2 on first matching warning
    --help, -h                   Show this help message

FAIL-ON KINDS:
    stale-sealed-overrides-fresh-plain   The example-app pattern: stale SealedSecret/
                                         SOPS overrides a fresh dotenv/configmap.
    stale-overrides-fresh                Generic: highest-precedence is older
                                         than runner-up by stale-threshold-days.
    multi-source-mismatch                Two or more `Plain` sources disagree
                                         on value hash.
    orphan-code-reference                Code reads an env var that has zero
                                         declarations.
    orphan-declaration                   Declaration exists but no code reads it
                                         (only fires when env_contracts
                                         is non-empty).
    any                                  Trip on any warning.

EXAMPLES:
    loct env-truth                                     # Top-problems markdown report
    loct env-truth --all                               # Full per-declaration dump
    loct env-truth --json | jq '.declarations | length'
    loct env-truth --name DATABASE_URL --json
    loct env-truth --paths k8s/,deploy/
    loct env-truth --fail-on stale-sealed-overrides-fresh-plain  # CI gate
    loct env-truth --all --md > ENV.md                 # Operator runbook

OUTPUT FORMAT:
    JSON: { schema_version, generated_at, roots, declarations[],
            orphan_reads[], template_drift[], summary }
    Markdown (default): H1 report → summary → Top problems (real conflicts)
              → template drift → full orphan lists.
    Markdown (--all): full per-declaration H3 with sources table and
              warning bullets, plus the active precedence table.

PRECEDENCE OVERRIDE:
    Default ranks live in `docs/env-truth-precedence.md`. Override per repo
    with:
        # .loctree/config.toml
        [env_truth]
        precedence = { dot_env = 99, sealed_secret = 50 }

RELATED COMMANDS:
    loct findings    Full structural findings; env-truth is a separate channel
    loct doctor      Cache/scope diagnostics (similar UX/exit-code shape)";
pub const ANCHORS_HELP: &str = "loct anchors - Emit deterministic code anchors\n\nUSAGE:\n    loct anchors --format json [PATH]\n\nThe output conforms to docs/contracts/loctree.anchors.v1.schema.json.\n";

pub(super) const SNAPSHOT_TRANSFER_HELP: &str =
    "loct snapshot - export/import the snapshot as one portable JSON envelope

USAGE:
    loct snapshot export <OUT.json> [--project PATH] [--json]
    loct snapshot import <IN.json> [--rebind] [--project PATH] [--json]

Export writes the current snapshot to one file using the versioned
`loctree.snapshot.export.v1` envelope; it never scans or mutates the cache.
Import saves the envelope into this checkout's cache exactly like a scan's
save. An envelope exported from another checkout is refused unless --rebind
rewrites its root-anchored paths onto this checkout. An incompatible
analysis generation is always refused (re-scan instead).

OPTIONS:
    --out PATH        Export destination instead of the positional path
    --in PATH         Import source instead of the positional path
                      Supply one path. Use ./-name for a leading dash.
    --rebind          Import only: rebind a foreign checkout's roots here
    --project PATH    Project root (defaults to current directory)
    --json            Structured summary (loctree.snapshot-transfer.v1)";

pub(super) const SNAPSHOT_PATH_HELP: &str =
    "loct snapshot-path - Resolve the published snapshot path (no body dump)

USAGE:
    loct snapshot-path [PROJECT] [OPTIONS]

DESCRIPTION:
    Prints the on-disk path of the project snapshot without loading or
    dumping its multi-megabyte body. With --json, snapshot_format identifies
    SQLite or JSON, and legacy_snapshot_path locates the JSON artifact.
    Use loct snapshot export FILE to obtain a portable JSON document.

    Snapshot is inventory SoT. Do not `cat` it into an LLM — stream rows
    with `loct inventory --jsonl` or query with `loct '.files[] | .path'`.

OPTIONS:
    --json             Structured JSON (path + artifacts + git context)
    --verbose, -v      Human mode: also list sibling artifact existence
    --project <PATH>   Project root (default: current directory)
    --help, -h         Show this help message

EXIT CODES:
    0   Snapshot file exists
    2   Path resolved but snapshot missing (run `loct` first)
    1   Root resolution / other error

EXAMPLES:
    loct snapshot-path
    loct snapshot-path --json
    loct snapshot-path /path/to/repo --json

RELATED COMMANDS:
    loct inventory --jsonl     Stream compact file rows + coverage receipt
    loct atlas                 Materialize repo-atlas pointer pack
    loct cache list            List all cached project buckets";

pub(super) const INVENTORY_HELP: &str = "loct inventory - Stream compact file inventory as JSONL

USAGE:
    loct inventory [PROJECT] [OPTIONS]

DESCRIPTION:
    Streams the snapshot file inventory as JSONL. First record is a
    coverage receipt (`record=receipt`); subsequent records are files
    (`record=file`) with compact fields only (path, loc, language, kind,
    flags, symbol/import counts) — not the full FileAnalysis blob.

    Coverage receipt computes `inventory_ratio = files_in_snapshot / git HEAD
    file count`. When ratio < 0.95 the command exits 3 (STOP): agents must
    not treat the inventory as complete.

    A missing or stale snapshot is scanned first, like every query command;
    pass `--no-scan` to read the cache as-is.

OPTIONS:
    --receipt-only         Pretty-print only the coverage receipt
    --no-receipt           Skip the leading receipt on the JSONL stream
    --include-tests        Include test files (excluded by default)
    --include-generated    Include generated files (excluded by default)
    --units-only           Only production code units (kind=code)
    --prefix <PATH>        Restrict rows to this path prefix
    --project <PATH>       Project root (default: current directory)
    --help, -h             Show this help message

EXIT CODES:
    0   Receipt ok (or ratio unknown) and snapshot loaded
    2   Snapshot unavailable (scan refused, or --no-scan over an empty cache)
    3   Coverage STOP (inventory_ratio < 0.95)
    1   Other error

EXAMPLES:
    loct inventory --receipt-only
    loct inventory --jsonl                 # alias: default is JSONL
    loct inventory --units-only | head
    loct inventory --prefix loctree-rs/src/
    loct inventory --no-receipt | jq -r .path

RELATED COMMANDS:
    loct snapshot-path --json   Where the snapshot lives
    loct atlas                  Pointer pack for sense/inventory/signals
    loct repo-view              Sense organ (hubs/health — not full list)";

pub(super) const ATLAS_HELP: &str = "loct atlas - Materialize loctree.repo-atlas.v1 pointer pack

USAGE:
    loct atlas [PROJECT] [OPTIONS]

DESCRIPTION:
    Writes a small on-disk pack under `.loctree/repo-atlas/` that points at
    the three organs without embedding snapshot bodies:

      sense      repo-view / agent.json (hubs, health, languages)
      inventory  snapshot.json files[] via `loct inventory --jsonl`
      signals    findings.json / loct follow / loct health

    Coverage receipt is included. If verdict is `stop`, agents should
    rescan before trusting inventory. A missing or stale snapshot is
    scanned first, like every query command; `--no-scan` reads the cache
    as-is.

OPTIONS:
    --out <DIR>        Output directory (default: <project>/.loctree/repo-atlas)
    --json             Machine-readable pointer summary on stdout
    --project <PATH>   Project root (default: current directory)
    --help, -h         Show this help message

EXIT CODES:
    0   Pack written; coverage ok or unknown
    2   Pack written but snapshot unavailable (scan refused, or --no-scan over an empty cache)
    3   Pack written; coverage STOP (ratio < 0.95)
    1   Write / resolve error

EXAMPLES:
    loct atlas
    loct atlas --json
    loct atlas --out /tmp/my-atlas

RELATED COMMANDS:
    loct inventory --receipt-only
    loct snapshot-path --json
    loct context --full          Context atlas (hubs/cards) — different organ
    loct repo-view               Sense overview";

pub(super) const HISTORY_HELP: &str = "loct history - Browse Git history and structural comparisons

USAGE:
    loct history [FILE] [--at REF] [--limit N] [--json]

OPTIONS:
    --at REF       Start revision (default HEAD), resolved to full SHA
    --limit N      Maximum commits, 1..1000 (default 20)
    --json         Full commit metadata and structural next commands

File paths are relative to the current directory, including from subdirectories.
History does not scan or modify the checkout. Follow the emitted diff commands
to ask what changed IN each listed commit: its frozen first-parent SHA -> its SHA.
For merges this is the net change relative to the first parent, not each parent
or a combined merge diff. Initial commits have no parent: JSON command is null
with boundary=initial_commit and a reason; no failing diff command is suggested.
JSON keeps at/file/commits/suggested_next and adds comparison endpoints and parents.
FILE filters the bounded timeline; structural diff commands compare the whole repo.
This differs from changes SINCE a commit to --at or the current working tree.

EXAMPLES:
    loct history src/main.rs --limit 10
    loct history --at v1.0.0 --json
";

pub(super) const ONBOARD_HELP: &str =
    "loct onboard - Interactive 5-section setup wizard, config.toml writer, and Skill + MCP installer

USAGE:
    loct onboard [OPTIONS]

DESCRIPTION:
    Runs the 5-section Loctree onboarding experience:
      1. What Loctree Is    Source structure and dependencies
      2. How It Works       100% local AST scan -> SQLite cache -> CLI + MCP
      3. Preferences        Configure scope, cache retention, parser, library mode
      4. Quick Start        Concrete next commands + MCP snippet after Finish
      5. Install Skill+MCP  Optionally install canonical loctree skill + loctree-mcp

    Writes valid `config.toml` atomically with `0600` permissions on Unix and
    sets `onboarding_completed = true`.

OPTIONS:
    --mode <tui|http>      Onboarding surface: tui (default) or http
    --web, --http          Shorthand for `--mode http`
    --scope <user|project> Config target: user (~/.loctree/config.toml, default)
                           or project (.loctree/config.toml)
    --port <PORT>          Local 127.0.0.1 HTTP port (default: 0 = ephemeral)
    --no-open              Do not launch a system browser in HTTP mode
    --non-interactive      Write defaults + onboarding_completed=true without prompting
    --install-skill        Install/update canonical loctree skill in detected agent dirs
    --no-install-skill     Skip Section 5 skill installation in non-interactive mode
    --install-mcp          Register loctree-mcp in detected MCP client configs
    --no-install-mcp       Skip Section 5 MCP registration in non-interactive mode
    --install-all          Shorthand for `--install-skill --install-mcp`
    --reset                Reset onboarding_completed=false on target scope
    --project <PATH>       Project root when using `--scope project` (default: .)
    --help, -h             Show this help message

EXAMPLES:
    loct onboard
    loct onboard --web
    loct onboard --web --no-open --port 0
    loct onboard --scope project --non-interactive
    loct onboard --non-interactive --install-all
    loct onboard --reset
";
