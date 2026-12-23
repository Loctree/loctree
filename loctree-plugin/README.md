# Loctree for Claude Code and Codex

Use Loctree to check dependencies before an edit, trace the effect of a
rename and find existing definitions. Start with `loct context` in a new
project. For a known file, try `loct slice PATH` and `loct impact PATH`.

| Component | What it provides |
|---|---|
| [Skills](skills/) | Ten workflows for exploring a project, reviewing findings and comparing task descriptions. Start with [loctree](skills/loctree/SKILL.md). |
| [Agents](agents/) | A pre-edit briefing, a refactor plan or a structural review. |
| [MCP](../docs/integrations/mcp-server.md) | Twelve tools served by `loctree-mcp` in Loctree 0.17.3. |
| [Claude Code hooks](hooks/hooks.json) | A session summary, search suggestions, read context and edit warnings. |
| [Codex instructions](codex/AGENTS.md) | A guide to the same skills and agents, with MCP configuration and optional [Codex hooks](codex/hooks/README.md). |

## Requirements

Install the [Loctree tools](../docs/installation.md) using one of these
commands, then check that `loct` and `loctree-mcp` are on PATH.

```sh
# Signed bundle
curl -fsSL https://loct.io/install.sh | bash
# Or npm
npm install -g @loctree/loctree
# Or Homebrew
brew install loctree/tap/loct
```

```sh
loct --version
loctree-mcp --version
loctree-lsp --version
```

The hooks use Bash, Python 3 and `jq`. The session card also uses
`timeout`. The [language server](../docs/integrations/lsp-server.md)
provides editor diagnostics and structural hover.

## Installation

### Claude Code

Start Claude Code from the repository root with the plugin directory.

```sh
claude --plugin-dir ./loctree-plugin
```

For another project, open that project and pass the absolute path to this
plugin directory. Check the skills offered by your host and ask for a
pre-edit briefing on a source file.

### Codex

[Codex reads global instructions](https://developers.openai.com/codex/guides/agents-md/)
from `AGENTS.md` in its configuration directory unless `AGENTS.override.md`
takes precedence. From the repository root, link the guide only if you
have no global instructions.

```sh
home_dir="${CODEX_HOME:-$HOME/.codex}"
mkdir -p "$home_dir"
if [ ! -e "$home_dir/AGENTS.override.md" ] && [ ! -e "$home_dir/AGENTS.md" ]; then
  ln -s "$PWD/loctree-plugin/codex/AGENTS.md" "$home_dir/AGENTS.md"
fi
```

If you already have instructions, keep them and add a line telling Codex
to read the absolute path to this [guide](codex/AGENTS.md) for Loctree
tasks. A file named `loctree-AGENTS.md` needs an explicit reference.
Keep the checkout available so the [skill links](codex/skills/README.md)
resolve. Configure MCP as shown in the guide, then start a new session.

## First run

1. Run `loct scan` from the root of the project you want to explore.
2. Ask for the imports and consumers of a source file. Compare the answer
   with `loct slice PATH` in the same project.
3. Before changing an interface, inspect direct and transitive consumers
   with `loct impact PATH`. Verify findings against the source.

## Claude Code hooks

On startup, clear or compaction, the session hook tries to load an existing
snapshot with `loct context --no-scan`. After a read or edit, hooks can
report dependencies and flag widely used files. Edit warnings use a
threshold of ten direct consumers. A search hint can appear before a Bash
command, and the search hook can add context after Grep or Bash.

Set environment variables before launching the host.

| Variable | Effect |
|---|---|
| `LOCTREE_FIRST_GUARD` | Advisory by default. Set to `strict` to block matching broad searches or `0` to disable the guard. |
| `LOCT_CARD_CACHE_TTL` | Session card cache lifetime in seconds. Defaults to 1800. |
| `LOCT_HOOK_LOG_FILE` | Override the log destination for read, edit and search hooks. |

## Troubleshooting

- If the context card is empty, check `loct snapshot-path --json` in the
  nearest checkout. Run `loct scan` there if needed. The card skips a
  missing snapshot and limits the query to ten seconds.
- If read or edit hints are missing, check that the host can run `loct`
  and `jq`. Look for hook logs under `~/.claude/logs/`.
- If a request arrives while the language server is loading a snapshot,
  retry after initialization. For MCP, check that the configured command
  is `loctree-mcp` and that the request targets the intended project.

## License

The [plugin license](LICENSE) is MIT. The [Loctree runtime license](../LICENSE)
is BUSL-1.1.

## Authoring

This plugin lives at [loctree/loctree-plugin](https://github.com/Loctree/loctree/tree/main/loctree-plugin). Issues and PRs welcome.

## License

This plugin is MIT-licensed (see [LICENSE](LICENSE)); the Loctree runtime it
drives (`loct`, `loctree-mcp`, `loctree-lsp`) is licensed under BUSL-1.1.
