# MCP Server Integration

`loctree-mcp` exposes Loctree's structural code intelligence through Model
Context Protocol over stdio or streamable HTTP.

Use it to explore the project snapshot from an MCP client. The server exposes
12 tools. Run `tools/list` in your client to check the available tools.
For reports such as `findings` and `coverage`, use the CLI.

## Installation

The [installation guide](../installation.md) covers the signed bundle,
npm, Homebrew and source builds. Each prebuilt package includes
`loctree-mcp`. For the server alone, Homebrew also offers
`brew install loctree/tap/loct-mcp`.

Check the installed version with `loctree-mcp --version`. The
[crates.io package](https://crates.io/crates/loctree-mcp) is available
at 0.15.2. Use a prebuilt package or build this checkout for 0.17.9.

### Docker / Glama

The repository's Dockerfile runs the server as a non-root user over
stdio. From the project root, build the image and mount the project.

```bash
docker build --build-arg VCS_REF="$(git rev-parse --short=8 HEAD)" -t loctree-mcp .
docker run --rm -i \
  --mount type=bind,src="$PWD",dst=/workspace,readonly \
  --mount type=volume,src=loctree-cache,dst=/data \
  loctree-mcp
```

The source mount is read-only. The server stores snapshots under
`/data/loctree-cache`. A hosted container can only analyze projects
available inside it.

## Configuration

```json
{
  "mcpServers": {
    "loctree": {
      "command": "loctree-mcp",
      "args": []
    }
  }
}
```

To run the server with npm without a global install, use this configuration.

```json
{
  "mcpServers": {
    "loctree": {
      "command": "npx",
      "args": ["-y", "--package=@loctree/loctree", "loctree-mcp"]
    }
  }
}
```

The explicit `--package` form selects the MCP server from the package.

## Tool Surface

| Tool | Use |
| --- | --- |
| `context` | Summarize the project structure, runtime and risks for a task. |
| `repo-view` | Check file counts, languages and project health. |
| `focus` | Inspect a directory's files, dependencies and consumers. |
| `slice` | Find what a file imports and which files depend on it. |
| `body` | Read a symbol's source and location. |
| `find` | Search for symbols and features or use regex mode for raw text. |
| `impact` | Identify direct and transitive consumers of a file. |
| `diff` | Compare the working tree with a Git revision. |
| `tree` | Browse the directory layout and line counts. |
| `follow` | Investigate signals such as unused exports, cycles and hotspots. |
| `suppressions` | Locate source annotations that suppress diagnostics. |
| `prism` | Compare the files selected for two or more task descriptions. |

For literal and regex `find`, `absence_trustworthy_for_scanned` describes
read coverage even when a preview is truncated. Private, ignored and binary
files can appear in the exclusion details without invalidating the scanned
result. An I/O or UTF-8 decoding failure makes the coverage incomplete.
`absolute_absence_trustworthy` remains false for these searches.

All 12 tools accept `project`. For a directory outside Git, set
`force_no_git` to `true`. By default the server caches one project
snapshot in memory. Use `--snapshot-cache-capacity COUNT` to change the
limit or set it to `0` to disable the memory cache.

For large results, look for `artifact_path` in the response. When present,
it points to the full result on the server.

## Snapshot freshness and concurrency

Each checkout coalesces concurrent snapshot requests. Two server-wide slots
limit disk hydration and scans for cold or large projects. Current resident
graphs and known small projects can answer while those slots are busy.
Checkout lock waits and response rendering use no slot. The request's
acquisition deadline is at most 60 seconds.

Adding, restoring, removing or renaming an eligible file invalidates the
saved graph. The same check applies in non-Git directories selected with
`force_no_git=true`. Questions waiting before the scan begins can share its
graph, including a scan started by the CLI or language server. If files
change during the scan, `snapshot_warning` explains the uncertainty. The
transient graph stays out of the disk index and the server's resident cache.
Questions arriving later can join a later scan.

Restart servers from earlier versions after upgrading. They share the checkout
lock file and can time out while the upgraded server scans.

## Recommended Flow

Start with `context` or `repo-view`, then use `focus` to narrow the search
to a directory. Locate a symbol with `find` and read it with `body`. Before
changing a file, inspect its dependencies with `slice` and check who uses
it with `impact`. Use `diff` to review structural changes.

## Examples

These examples show the `params` object for an MCP `tools/call` request.
Use the project root as the server's working directory or replace `.`
with an absolute path on the server.

Inspect a file and its consumers.

```json
{"name":"slice","arguments":{"project":".","file":"src/hooks/useAuth.ts","consumers":true}}
```

Search documentation for unfinished work.

```json
{"name":"find","arguments":{"project":".","name":"TODO|FIXME","mode":"regex","file":"docs"}}
```

Compare the current tree with the previous commit.

```json
{"name":"diff","arguments":{"project":".","since":"HEAD~1"}}
```

## Troubleshooting

If the server fails to start, run `command -v loctree-mcp` in a shell.
Use the absolute binary path in your client if its `PATH` differs.

For a scratch directory outside Git, opt in explicitly.

```json
{"name":"context","arguments":{"project":"/tmp/scratch","force_no_git":true}}
```

If results appear stale, call `context` with `fresh` set to `true` or run
`loct scan` in the project root.

## See Also

- [loctree CLI Reference](../cli/commands.md)
- [CI/CD Integration](./ci-cd.md)
