# `impact` Flags & Parameters

## MCP (`mcp__loctree-mcp__impact`)

- `project`: Repository root path.
- `file`: File path to analyze blast radius for.
- `depth`: Optional reverse-dependency traversal depth (default: unlimited).
- `force_no_git`: Allow non-git root.

Notes: Emits complete `direct_consumers` and `transitive_consumers` lists and fails closed (`safe_to_delete: false`) until manifest/entrypoint/dynamic surfaces are verified independently.

## CLI (`loct impact <FILE>`)

- `--depth <N>`: Optional traversal cap (default: unlimited).
- `--root <PATH>` / `--project <PATH>`
- `--include-ignored`: Ephemeral scan including `.loctignore` surfaces.
- `--json`
