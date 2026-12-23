# Codex search hook

Install the optional Loctree search guard from the repository root.

```sh
make ai-hooks CLI=codex HOOKS=loctree
```

The [installer](../../../scripts/install-ai-hooks.sh) registers the local
Loctree marketplace and installs `loctree-first@loctree-local`. Keep the
checkout available for updates. This selection installs the Loctree hook
without the optional AICX recall plugin. Restart Codex after installation.

The [hook registration](../../../ai-hooks/codex/loctree-marketplace/loctree-first/hooks/hooks.json)
runs a Python 3 guard before Bash commands. In advisory mode a broad
repository search can proceed and the agent receives a suggested Loctree
query. A search limited to a specific file can proceed without a hint.

Set `LOCTREE_FIRST_GUARD=strict` in the environment before launching Codex
to block matching broad searches. Set it to `0` to turn the guard off.
For a missing hint, inspect the plugin list with `codex plugin list` and
check the environment of the process that started Codex.

If an MCP call fails, retry tool discovery or run the corresponding
[CLI command](../AGENTS.md#mcp-configuration-and-tools). Use direct text
search when you need files outside the indexed snapshot.

See the [hook guide](../../../ai-hooks/README.md) for other installations.
