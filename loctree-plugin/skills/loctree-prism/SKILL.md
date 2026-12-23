---
name: loctree-prism
description: Compare two or more descriptions of a change to see where their files, runtime effects and verification steps differ. Use before deciding whether to split work.
argument-hint: '"<first description>" "<second description>" ["<another description>" ...]'
allowed-tools:
  - mcp__loctree-mcp__prism
---

# Compare task descriptions with Prism

Take at least two distinct descriptions from `$ARGUMENTS`. Keep each quoted
description together. If only one is available, ask for a second before
calling `mcp__loctree-mcp__prism`. Pass the repository root as `project` and
the descriptions as a single `task` array.

```json
{
  "task": ["update parser", "extend grammar"],
  "no_aicx": true
}
```

The example uses the server's current project and disables the optional
AICX history. The equivalent CLI command from the project root is

```sh
loct prism --task "update parser" --task "extend grammar" --no-aicx --json
```

Prism builds context for all descriptions from one snapshot. Use
`loct context` to explore a particular file or module in more detail.
See [flags and parameters](references/flags.md) for additional options.

## Read the result

Check `schema_version` before interpreting the JSON. Loctree 0.17.3 emits
`loctree.prism.v1.1`. Each entry in `axes` includes an axis name, a score
from 0 to 3 and supporting evidence. The five scores add up to `total_score`.

| Axis | What contributes to the score |
|---|---|
| `spread` | Variety of evidence, such as code, runtime information and documentation |
| `runtime_centrality` | Runtime signals and the presence of files central to execution |
| `authority_diversity` | Number of distinct evidence labels across the descriptions |
| `drift_risk` | Low file overlap, weak matches in history, stale snapshots or uncommitted changes |
| `closure_evidence` | Verification commands and likely tests for the task. Generic tests suggested for heavily imported files are excluded. |

Lead with the score, `band` and `band_action`. Use the action field for
automation and explain the `recommendation` in your own words.

| Score | `band_action` | Suggested response |
|---|---|---|
| 0–4 | `abort` | End the comparison and continue the original task. |
| 5–8 | `memo` | Keep a short note on the differences. |
| 9–12 | `pass` | Record the differences and check whether separate tasks are needed. |
| 13–15 | `doctrine` | Separate the tasks and document the expected result and regression check for each. |

Explain the two strongest contributors using `axes[].evidence`. Report
`overlap.union_files` and `overlap.shared_files_all_tasks` alongside
`overlap.average_pairwise_jaccard`. A value near 1 means the file sets
largely coincide. A value near 0 suggests little overlap. Check the union
size first because empty results give little evidence.

Use `task_summaries` to name relevant files and suggest verification steps.
A high score can reflect the presence of tests even when the file sets
overlap. Identify the result as `LoctreeDerived`, check it against the code
and the user's goals, and flag gaps in coverage. Reuse a comparison while
the descriptions, snapshot and history inputs remain unchanged.
