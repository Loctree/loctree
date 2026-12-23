---
name: loctree-repo-view
description: Summarize an unfamiliar repository by file count, total lines of code, languages, heavily imported files and structural findings. Use when asked for a repository overview.
argument-hint: "[no arguments]"
allowed-tools:
  - mcp__loctree-mcp__repo-view
---

# /loctree:repo-view — repository overview

Call `mcp__loctree-mcp__repo-view` with `project` set to the repository
root. Omit it only when the server already uses that directory.
See [parameters](references/flags.md).

## Report the overview

- Summarize `summary.files`, `summary.total_loc`, `summary.edges` and
  `summary.languages`. The language list describes indexed files. The line
  count covers the whole scan.
- List the most imported files from `top_hubs` with their importer counts.
- Give cycle, dead export and twin counts from `health`. Check snapshot
  freshness before interpreting them.
- Use `quick_wins.dead_to_remove` as candidates for review. Check
  `dead_to_remove_total` and `dead_to_remove_truncated` before describing the
  list as complete. Verify external and dynamic uses before suggesting edits.

For example, summarize a small project as *Three Rust files, four lines of
code and two dependency edges. One export needs a usage check.* Include
only figures present in the current response. If the server cannot load
a snapshot, check `loct snapshot-path --json` and run `loct scan` if needed.

Use `context` for entry points, runtime evidence and verification commands.
Skip a separate overview if the context already answers the question.

## Pair with

- After repo-view → `/loctree:tree` for directory structure with LOC
- After repo-view → `/loctree:focus` on the largest top-level directory
- After repo-view → `/loctree:context` if planning meaningful structural work

## Anti-patterns

- Treating a previous `repo-view` as current after the living tree, branch, or
  snapshot moved. Refresh when the receipt or worktree says the map is stale.
- Using `repo-view` for symbol search — that's `/loctree:find`.
- Treating the language list as definitive coverage — `repo-view` shows what's *scanned*, not what the analyzer fully understands. For language-aware features (live AST, semantic tags) check the LSP capabilities instead.
