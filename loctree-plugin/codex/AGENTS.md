<!-- loctree-advise: v1 -->
# Loctree for Codex

Use Loctree to understand a checkout before changing its structure. Run
`loct` commands from the repository root. For MCP requests, pass the
absolute checkout root as `project` so results refer to the right worktree.

## When to use Loctree

- In an unfamiliar repository, start with `context`. Read the atlas manifest
  and follow its links through the risk register. Use `repo-view` for a
  quick overview or `focus` for one directory.
- Before editing a file, inspect its imports, exports and consumers with
  `slice`. Before deleting, renaming or changing a public interface, run
  `impact` and check transitive consumers, manifests and runtime entry points.
- Before creating a symbol, look for existing definitions with `find`.
  Inspect a candidate with `body` and check its uses with `loct occurrences NAME`.
- For a cleanup or review, use `follow` to investigate cycles, duplicates,
  unused exports or heavily imported files. Check each finding against
  source and run the project's tests before reporting a fix.

## When to skip or supplement the map

Skip a fresh scan for a spelling correction or a debugging loop where you
already have current evidence. Use direct reads, grep or `rg` for raw text,
unindexed files or a question the analyzer cannot answer. A missing edge
can reflect dynamic loading, generated code or incomplete language coverage.
Zero reported consumers alone is insufficient evidence for deletion.

Check `loct snapshot-path --json` if results seem stale or incomplete.
Run `loct scan` in the intended checkout to refresh the snapshot.

## Public Loctree feedback

For a bug, missing feature, slow or misleading result, or a case requiring
a fallback, search https://github.com/Loctree/loctree/issues first.
Prepare a report with `loct --version`, OS, installation method, exact
command or MCP request, a minimal reproducer, expected and actual output,
snapshot scope/coverage and the fallback that worked. Replace sensitive
paths and source with a small synthetic example. Share the draft with the
user and get permission before posting.
<!-- /loctree-advise -->

## Skills

Resolve links from the original directory containing this guide. If the
guide is a symlink, follow it to the plugin checkout first. When the user
requests one of these workflows, read its skill file and follow the steps.
The slash forms below are shorthand for the workflows. Host support for
slash commands varies.

| Request | Skill file | Purpose |
|---|---|---|
| `/loctree` | [loctree](../skills/loctree/SKILL.md) | Choose a starting query for the task. |
| `/loctree:context` | [loctree-context](../skills/loctree-context/SKILL.md) | Build and read the context atlas. |
| `/loctree:slice FILE` | [loctree-slice](../skills/loctree-slice/SKILL.md) | Inspect dependencies, consumers and exports. |
| `/loctree:impact FILE` | [loctree-impact](../skills/loctree-impact/SKILL.md) | Trace direct and transitive consumers. |
| `/loctree:find QUERY` | [loctree-find](../skills/loctree-find/SKILL.md) | Locate text, definitions and importers. |
| `/loctree:focus DIR` | [loctree-focus](../skills/loctree-focus/SKILL.md) | Explore a module and its connections. |
| `/loctree:follow SCOPE` | [loctree-follow](../skills/loctree-follow/SKILL.md) | Investigate a class of findings. |
| `/loctree:repo-view` | [loctree-repo-view](../skills/loctree-repo-view/SKILL.md) | Get a repository summary. |
| `/loctree:tree` | [loctree-tree](../skills/loctree-tree/SKILL.md) | List paths and line counts. |
| `/loctree:prism` | [loctree-prism](../skills/loctree-prism/SKILL.md) | Compare two or more descriptions of a change. |

## Agents

Use these instructions directly or delegate to the named agent when
the host supports it and the user allows delegation.

- [pre-edit-context](../agents/pre-edit-context.md) gives a short briefing
  before an edit. Provide the file, intended change and relevant symbols.
- [refactor-impact-scout](../agents/refactor-impact-scout.md) plans a
  module split, migration or public API rename with checks for each stage.
- [structural-reviewer](../agents/structural-reviewer.md) examines a
  widely used file or a proposed merge and ranks findings by severity.

## MCP configuration and tools

With `loctree-mcp` on PATH, add this entry to the existing Codex
`config.toml` (normally `~/.codex/config.toml`) if it is absent.

```toml
[mcp_servers.loctree-mcp]
command = "loctree-mcp"
```

Restart Codex and check `codex mcp list`. The 0.17.3 server advertises
12 tools through `tools/list`. Use the CLI equivalents when MCP is unavailable.
Configure [loctree-lsp](../../docs/integrations/lsp-server.md) separately
in an editor for language server features.

| MCP request | CLI example |
|---|---|
| `context()` | `loct context` |
| `repo-view()` | `loct repo-view` |
| `tree()` | `loct tree` |
| `focus(directory="src")` | `loct focus src` |
| `slice(file="src/lib.rs")` | `loct slice src/lib.rs` |
| `impact(file="src/lib.rs")` | `loct impact src/lib.rs` |
| `find(name="parse", mode="where-symbol")` | `loct find parse --where-symbol` |
| `body(symbol="parse")` | `loct body parse` |
| `follow(scope="cycles")` | `loct follow cycles` |
| `diff(since="HEAD~1")` | `loct diff --since HEAD~1` |
| `suppressions()` | `loct suppressions` |
| `prism(task=["update parser", "extend grammar"])` | `loct prism --task "update parser" --task "extend grammar"` |

For literal text use MCP `find` with `mode="literal"` or
`loct find QUERY --literal`. Use `--discover` for wider matches.

## Hooks

The [optional Codex hook](hooks/README.md) checks Bash searches before
execution. Its default advisory mode suggests a structural query. Use
`LOCTREE_FIRST_GUARD=strict` to block matching searches or
`LOCTREE_FIRST_GUARD=0` to disable the guard. Linking this file alone
does not install hooks. Run `loct context` manually when starting a session
without automatic context.

## Authority labels

Keep evidence labels with the claims they support. Check the current
checkout and runtime before relying on historical results.

| Label | Meaning |
|---|---|
| `repo_verified` | Evidence read from the repository. |
| `loctree_derived` | A conclusion drawn from the indexed structure. |
| `aicx_operator` | A user decision recorded in prior history. |
| `aicx_agent` | An earlier agent's observation or result to verify. |
| `aicx_failure` | A previous failure to consider before retrying. |
| `semantic_guess` | A heuristic that needs confirmation. |
| `stale_or_unknown` | Missing or outdated evidence. Check again. |

## References

[Plugin setup](../README.md) · [Plugin manifest](../.claude-plugin/plugin.json) ·
[MCP configuration](../.mcp.json) · [MCP guide](../../docs/integrations/mcp-server.md) ·
[CLI commands](../../docs/cli/commands.md)
