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
payloads but do not use this single-root shortcut. `--fresh` requires a full
scan. Inherited TypeScript config files are fenced by their
resolved locations and bytes. Deep-index builds retain payload deduplication
but require independent scans until their external index inputs can be fenced.
Authored absolute paths and file URIs are preserved literally; if their meaning
is tied to the producing checkout, the cross-checkout shortcut declines rather
than redirecting them. Derived owned paths are rebound using typed fields.

The effective analysis profile also guards ordinary warm reads, including
changes to ignored project configuration. Changing retention alone does not
invalidate analysis. Freshness uses the same path selection and ignore rules as
the scanner, with a path-only check for candidate additions, restorations,
deletions and renames. Extensionless candidates are listed conservatively so the
check can avoid opening them for classification. Indexed bytes are still
verified against the parser's content hashes. These checks also work when Git
is absent or reports a clean tree. Ignored resolver dependencies can still
require an explicit `--fresh`.

## Concurrent acquisition

Automatic refresh takes the checkout's existing writer lock before deciding
whether to scan. A scan announces an opaque identity under that lock before
reading the analysis inputs. A waiting query records the identities it sees
when it enters acquisition. A completed scan can serve that query only if
its identity differs from both the scan already in progress and the previous
completed result. The checkout lock orders announcements and completions.
No clock establishes eligibility. Shared replies also require matching scan
settings, including the publication format and Git handling. A full scan can
answer either kind of request. An incremental scan can answer an ordinary
request. Replies without a recorded scan mode count as incremental.

A completed scan can be read outside the checkout writer lock. A stable
result points to the exact committed SQLite generation. A scan that sees
its inputs change answers with a warning and leaves the saved generation
alone. Its graph is handed off separately, through one replaceable reply
file per checkout. A partial write remains in a staging file and is ignored
by readers. A later question checks the current saved index or waits for a
later scan. An automatic query makes one scan attempt. Explicit index-writing
commands require stable inputs before publication.

A request has one acquisition deadline of at most 60 seconds for lock waits.
`LOCT_LOCK_TIMEOUT_MS` can shorten it. Timeout messages identify the checkout
or server and its lock holder when available. If a writer exits early, the
kernel releases the lock and the next waiter makes the decision again. Older
programs sharing the cache continue to read the committed index. Restart older
servers after upgrading because both versions share the writer lock and older
servers can time out during a longer scan.

Read-only queries can still read a committed SQLite generation while another
process builds. `--fail-stale` refuses stale data. `--no-rescan` can return the
last readable generation with a stale warning. Explicit `--no-scan` can inspect
a saved graph against live source in a non-Git directory. SQLite immutable mode
is used only when the cache cannot be written and the database has no WAL
sidecar. Writable caches and databases with WAL use SQLite locking.

HTTP sessions and stdio requests within one MCP process share in-flight
snapshots per project. Two server-wide slots limit cold or large snapshot
loads and scans. Waiting for the checkout writer happens before taking a slot.
Known projects with fewer than 2,000 indexed files can load or scan without a
slot, and any current graph in memory can answer without one. A tool holds its
graph lease while it answers. The slot is released before composing the
response. A transient graph can be shared by eligible in-flight questions.
It stays out of the resident cache and gets a `snapshot_warning` in JSON
responses.

To check concurrent acquisition, run a serial `loct slice PATH --json`, six
parallel calls against a cold checkout, and six more after a one-line edit.
Give each process an isolated home and all processes in a batch the same
absolute cache directory. Compare every response with the serial response
for the same source state and count committed SQLite generations. Record wall
time, CPU time and peak resident memory. For HTTP MCP, use eight simultaneous
client sessions on one checkout and then on four checkouts. Run each case
against a fresh server and cache. Use local repositories with representative
language mixes as well as a synthetic repository large enough to expose
memory amplification.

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

Configure retention in your user settings at `~/.loctree/config.toml` or
`$LOCTREE_CONFIG_DIR/config.toml`. Loctree ignores a project-level `[cache]`
section and reports where it found it.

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

Preview and forced cleanup use the same eligibility checks and report busy
indexes. For an index of another version, an age-only clean uses the latest
access or modification time of the database and its journals. If access time is
unavailable, modification time applies. For the unversioned `snapshot.db` of
older releases, and for current indexes, only the last write counts. A full or size-limited clean can remove
a retired index at any age. When size and age limits are combined, age still
limits the eviction of current indexes if the size target cannot be reached.
Automatic cleanup retains its grace period.

Cleanup checks for retained index references before removing shared analysis.
It removes orphaned objects even if an interrupted publication left no payload
or lease. SQLite journals are removed before the corresponding database, and a
journal removal failure leaves the database in place. Atlas cleanup skips
symbolic links to atlas and run directories.

Cleanup inventories before deleting and fails closed on incomplete or unreadable
metadata. Strict `--no-scan` / `--fail-stale` reads do not refresh retention markers
or create indexes. SQLite may initialize WAL bookkeeping in writable caches. Existing `cache list` / `cache clean` understand shared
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
acquisition authority. An index identity distinguishes a recreated index from
the previous one, even when generation numbers repeat. Editor requests use the
same refresh path, and diagnostics can stay empty while a graph is pending.
The root, its subdirectories and discovered workspaces are valid project
selectors. An unknown project is an error. Unsaved editor buffers continue to
use the live AST independently.
