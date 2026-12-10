# `slice` Flags & Parameters

## MCP (`mcp__loctree-mcp__slice`)

- `project`: Repository root path.
- `file`: Repo-relative path to slice.
- `consumers` (`true` default) / `no_consumers` (`false` default): Include or suppress reverse consumers (`include_consumers = consumers && !no_consumers`).
- `depth`: Maximum traversal depth (default: `2`).
- `rescan`: Force fresh snapshot before slicing so newly created files appear.
- `force_no_git`: Allow non-git root.

## CLI (`loct slice <PATH>`)

- `--consumers` / `-c` (default), `--no-consumers`
- `--depth <N>`
- `--rescan`
- `--include-untracked` (include git-untracked files in-memory)
- `--include-ignored` (ephemeral include for `.loctignore` files)
