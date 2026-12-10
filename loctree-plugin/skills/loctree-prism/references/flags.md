# `prism` Flags & Parameters

## MCP (`mcp__loctree-mcp__prism`)

- `project`: Repository root path.
- `task`: Array of at least two task framings (`task=["framing A", "framing B"]`).
- `with_aicx` (`true` default) / `no_aicx` (`false` default): Toggle AICX overlay contribution.
- `aicx_project`: Override AICX project bucket.
- `limit`: Max example items per section (default: `8`).
- `force_no_git`: Allow non-git root.

## CLI (`loct prism`)

- `--task <TEXT>` (repeat 2+ times)
- `--project <PATH>`
- `--with-aicx` / `--no-aicx` / `--aicx-project <BUCKET>` (alias `--aicx-bucket`)
- `--json`
