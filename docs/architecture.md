# How Loctree analyzes a project

Run `loct scan` at the repository root to build a snapshot. Loctree extracts files,
symbols and dependency edges. It also recognizes selected runtime relationships,
such as event handlers that have no direct imports. Parser coverage varies by
language. A missing edge alone does not establish that a file is unused.

## Inspect the results

- Use `loct repo-view` to see the project layout and dependencies.
- Use `loct slice <file>` for a file's imports and consumers.
- Use `loct impact <file>` before changing a shared module.
- Use `loct doctor` to investigate stale or missing analysis.

The [MCP server](integrations/mcp-server.md) exposes structural queries to
clients. The [language server](integrations/lsp-server.md) also uses open
editor buffers for supported live syntax queries. Unsaved edits can therefore
differ from the snapshot on disk.
