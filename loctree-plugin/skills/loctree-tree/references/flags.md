# `tree` Flags & Parameters

## MCP (`mcp__loctree-mcp__tree`)

- `project`: Repository root path.
- `paths`: Array of path prefixes to restrict traversal.
- `path_filter`: Regex filter on relative paths.
- `depth`: Maximum directory depth (`None` = full depth).
- `loc_threshold`: Highlight files at or above N lines (default: `500`; does not filter tree).
- `files_only`: Emit flat `files[]` array instead of `directories[]`.
- `top` / `summary`: Cap `top_files` list to top N largest files.
- `show_hidden` / `show_ignored` / `find_artifacts` / `force_no_git`.

## CLI (`loct tree [PATHS...]`)

- `--files` / `--match <REGEX>` / `--depth <N>` / `--top <N>` / `--summary`
- `-a` (`--hidden`) / `--show-ignored` / `--find-artifacts` / `--json`
