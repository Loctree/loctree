# `focus` Flags & Parameters

## MCP (`mcp__loctree-mcp__focus`)

- `project`: Repository root path.
- `directory`: Target directory path (e.g. `src/components`).
- `consumers` (`true` default) / `no_consumers` (`false` default): Match CLI `--no-consumers` semantics.
- `depth`: External dependency traversal depth (default: `2`).
- `rescan`: Force a fresh snapshot before focusing so newly created files appear.
- `force_no_git`: Allow non-git root.

## CLI (`loct focus <DIRECTORY>`)

- `--consumers` / `-c` (default), `--no-consumers`
- `--depth <N>`
- `--root <PATH>` / `--json`
