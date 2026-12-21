# Complete snapshots, shared storage, bounded retention

Snapshots retain their complete analysis facts and source context. Storage
retention never shortens a line, drops a symbol or changes the analysis universe.

## One payload, many checkout views

The cache namespace contains immutable `objects/<digest>/snapshot.json` payloads.
The digest covers the complete analysis after projecting typed owned paths to
stable coordinates and excluding scan timestamps, duration, Git labels and file
mtimes. Source strings are never rewritten. Different dirty content, scope,
configuration or analyzer generations cannot be merged merely because HEAD is
the same.

Existing `projects/<id>/<branch>@<sha>/snapshot.json`, flat and `latest/` paths
are atomic hardlink aliases. They do not contain another full payload. A small
`snapshot.view.json` records the checkout's metadata and mtimes, original payload
coordinates and payload checksum. Library acquisition validates the binding and
restores the requested checkout's typed paths and provenance. The immutable JSON
itself remains a complete snapshot with the provenance of its first producer;
read the adjacent view for the selecting checkout's provenance. This distinction
also matters when examining files directly instead of using CLI/MCP/LSP.

Canonical, single-root scans additionally publish an input lookup. Parallel Git
worktrees sharing a cache namespace automatically reuse an identical input
state before scanning. The key includes Git common-directory identity, relative
scope, analyzer generation, relevant environment, complete file names and bytes,
ignore rules and analysis configuration. Custom extension/ignore/depth/library
profiles cannot seed the default lookup. Multi-root scans still deduplicate equal
payloads but do not use this single-root shortcut. `--fresh` always scans. Inherited TypeScript config files are fenced by their
resolved locations and bytes. Deep-index builds retain payload deduplication
but require independent scans until their external index inputs can be fenced.
Authored absolute paths and file URIs are preserved literally; if their meaning
is tied to the producing checkout, the cross-checkout shortcut declines rather
than redirecting them. Derived owned paths are rebound using typed fields.

The effective analysis profile also guards ordinary warm reads, including
changes to ignored `.loctree/config.toml`. Changing retention alone does not
invalidate analysis. Cached parser facts require a matching source-content hash,
not just matching whole-second mtime and size. The persisted freshness fence is
built from exactly the bytes the parser consumed. Warm freshness checks verify
indexed bytes even when Git reports a clean tree; Git's stat cache can miss
same-size, same-second edits. Untracked ignored/generated
resolver dependencies remain an explicit `--fresh` case; the shortcut does not
claim to replace that existing operation.

## Symbol topology ownership

Completed snapshots own C-family and Swift topology only in `symbol_graph`.
`FileAnalysis.symbol_fragment` is transient parser output; snapshot assembly
moves it into the graph and omits it from file rows. Legacy JSON/SQLite loads
release duplicate fragments without rewriting disk. Swift protocol witness
credits keep only a small `(owner name, declaration range)` projection.

The graph carries an optional `syntax_replay` undo journal: parser prefix
lengths, rewritten candidate names/indices, and ownership of otherwise dropped
unresolved occurrences. It stores no second set of symbols, resolved occurrences,
or edges. Incremental scans restore the parser graph, move unchanged file entries,
and resolve against the current definition universe. Compiler upgrades that
mutate parser nodes cause a conservative reparse. Legacy graphs without replay
and graph-less C-family sibling seeds also reparse. The storage profile differs
from older fragment-dependent writers, preventing unsafe mixed-writer reuse;
existing snapshots remain readable and wire schema versions stay unchanged.

SQLite reuses freed pages after bloated rows are replaced. WAL checkpointing
alone does not shrink the database file; checkout saves do not automatically
run `VACUUM`. Fresh databases reflect deduplicated storage immediately. Explicit
cache cleanup/rebuild can reclaim old high-water allocation; read-only queries
never compact or migrate the database.

MCP additionally bounds resident cache retention by project count and 512 MiB
of estimated weight (twice serialized bytes, streamed without a payload buffer).
LRU eviction releases cache-owned Arcs; a snapshot over that budget is served
for the active request without retention. This estimate is not a hard process
RSS limit: active requests and allocator behavior remain outside that budget.

## Automatic retention

Configure the existing project `.loctree/config.toml`:

```toml
[cache]
auto_clean = true
max_size = "8GB"
older_than = "7d"
cleanup_interval_seconds = 300
idle_grace_seconds = 1800
```

These are defaults, chosen as a starting policy. Size and age use the same units
and parser as `loct cache clean --max-size 8GB --older-than 7d`; no new cleanup
flags are introduced. The policy manages the selected cache namespace. Use a
separate absolute `LOCT_CACHE_DIR` for independent budgets.

Writable acquisition and publication run regular cleanup at the configured
interval; size pressure bypasses that delay. Idle payloads expire by age or,
oldest first, to meet the size budget.
Views, input hints and generated artifacts count toward the namespace budget;
input hints also have independent count and metadata budgets. Live Snapshot
owners hold process-released file locks: current queries, cloned
diff baselines and in-flight reads remain protected. A later save replaces only
that owner's lease. Process exit releases locks without stale PID leases or
heartbeats. Active data can temporarily exceed the budget. Idle grace yields to
size pressure, so recent unheld history cannot grow past the budget indefinitely.
Historical aliases and reports retire independently of an active payload;
at most 1024 unleased historical view directories are retained. Interrupted unpublished
objects cannot permanently stall cleanup. Legacy migration uses hardlinks when
possible and keeps the original readable artifact if filesystems differ.

Cleanup inventories before deleting and fails closed on incomplete or unreadable
metadata. Strict `--no-scan` / `--fail-stale` reads do not refresh retention markers
or create cache files. Existing `cache list` / `cache clean` understand shared
payloads, active owners and orphan retirement. On Unix, size accounting deduplicates
hardlinks by device and inode; it measures file bytes, not APFS clone allocation.

## Explicit source read choices

`body` has no implicit line or character cap. An attempted read containing a
line of at least 1 MiB returns an actionable warning/refusal before dumping it:

```sh
loct body file.rs:1-1 --max-chars 4096
loct body file.rs:1-1 --no-limit
```

`--max-lines` still bounds lines; one minified line can itself contain megabytes.
An explicit character cap is Unicode safe and reports the returned and complete
character counts. `--no-limit` chooses full output; it does not override an
explicit `--max-lines`. CLI diagnostics stay on stderr, preserving JSON stdout.
MCP and LSP expose the corresponding `max_chars` / `no_limit` choices and a
structured refusal. Unlimited body metadata has `line_cap: null`.

The LSP watcher filters cache/log outputs using the canonical scan input rules,
coalesces bounded wakeups, retains edits during scans/backoff and uses the shared
acquisition authority. Structural and configuration changes request a fresh scan;
unsaved editor buffers continue to use the live AST independently.
