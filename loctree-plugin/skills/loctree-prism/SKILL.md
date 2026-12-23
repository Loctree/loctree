---
name: loctree-prism
description: Compare two or more task descriptions using repository evidence.
---

Run `loct prism --task "update parser" --task "extend grammar" --json`
or call the MCP `prism` tool with a list of tasks. Check file overlap,
runtime boundaries and the evidence for each axis before splitting work.
A higher score indicates greater divergence between the proposed tasks.
See [flags](references/flags.md) for additional options.
