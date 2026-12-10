# `context` Flags & Parameters

## MCP Parameters (`mcp__loctree-mcp__context`)

- `project`: Repository root path (always pass explicitly).
- `file`: Optional file path to focus context.
- `task`: Semantic task hint (ranks within `scope` when set).
- `scope`: List of structural selectors (`path:`, `tag:`, `import:`, `reach:`).
- `scope_mode`: `"all"` (AND, default) or `"any"` (OR/union).
- `changed`: Limit to git-changed files (`false` default).
- `with_aicx` / `no_aicx`: Enable/disable AICX memory overlay (`with_aicx: true` default).
- `aicx_project` (alias `aicx_bucket`): Explicit AICX project identity (`owner/repo`).
- `format`: `"json"` (default) or `"markdown"`.
- `section`: Zero-based cursor (`0..total_sections-1`) for markdown pagination; emits full `## ` sections without mid-section chopping.
- `fresh` / `no_scan` / `fail_stale` / `force_no_git`: Snapshot freshness & non-git policy.

## CLI Parity (`loct context`)

- `loct context --scope path:a --scope path:b --scope-mode any --task "fix bug"`
- `loct context --aicx-project Org/Repo --markdown --full`
- `LOCT_CONTEXT_LIKELY_TESTS_LIMIT` and `LOCT_CONTEXT_MEMORY_LIMIT` are opt-in only (unlimited by default).
