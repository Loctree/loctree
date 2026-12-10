---
name: loctree-prism
description: Score drift, spread, runtime centrality, authority diversity, drift risk and closure evidence across two or more task framings. Use the 0..15 score to decide when to request a review.
argument-hint: "<task1> <task2> [<task3> ...] (two task framings minimum)"
allowed-tools:
  - mcp__loctree-mcp__prism
---

# /loctree:prism — conceptual smear evidence

Call `mcp__loctree-mcp__prism` with at least two task framings from `$ARGUMENTS`. The `loctree.prism.v1` result identifies the next review step.

## When to request a review

Use Prism to distinguish tasks with a shared implementation from tasks split across runtimes and owners.

- **Same-truth signal** — high overlap, low spread, single authority cluster, low drift risk → `total_score` 0..4 → action `abort` (no review needed; one truth already)
- **Local-note signal** — moderate overlap, single runtime cluster, but evidence not yet captured → `total_score` 5..8 → action `memo` (corpus tag suffices)
- **Review signal** — divergent results across runtimes and evidence of drift give a score of 9..12 (`pass`). Request a review.
- **Doctrine-ready signal** — fully fragmented, high authority diversity, closure evidence already cached → `total_score` 13..15 → action `doctrine` (write canonical decision into context corpus)

Check the score before requesting a review.

## Five axes (each 0..3, total 0..15)

| Axis | What it measures | High score signal |
|---|---|---|
| `spread` | Surface-kind diversity across tasks | code + runtime + tests + docs all present |
| `runtime_centrality` | Hub overlap in runtime call graph | many central files, deep runtime signals |
| `authority_diversity` | Number of distinct authority labels (`repo_verified`, `loctree_derived`, `aicx_operator`, etc.) | 3+ distinct authorities |
| `drift_risk` | Average pairwise file overlap + low lexical memory + dirty cache | low overlap, missing memory, stale snapshot |
| `closure_evidence` | Verification gates + likely tests touching the surface | gates present, tests likely |

Total score is the sum. Bands: `0..=4`, `5..=8`, `9..=12`, `13..=15`.

## Reporting

After the prism JSON arrives, surface clearly:

1. **`total_score` and band** — lead the report.
2. **Band-action verdict** — translate the band to the canonical action keyword (`abort` / `memo` / `pass` / `doctrine`). The runner derives this same mapping from `total_score`; surfacing it explicitly makes the gating decision auditable.
3. **Top axis contributors** — the two highest-scoring axes drive the verdict.
4. **Overlap summary** — `union_files`, `shared_files_all_tasks`, `average_pairwise_jaccard`. Low Jaccard with high union = real divergence.
5. **`recommendation` string** — the human-readable next step (loctree's own English summary; not the action keyword).

## Authority

Prism carries `loctree_derived` snapshot-and-scoring evidence. It is useful for
comparing task surfaces, but the score does not supersede operator intent or
runtime evidence. Use the action keyword to choose the next step.

## Pair with these

- Before prism, run `/loctree:context` to materialize the Atlas — prism reads the same dense ContextPack per-task and needs the cache warm.
- For scores of 9..12 or 13..15, include `total_score` and `axes` in the review request. Cite the applicable range and action.
- For scores of 5..8 (`memo`), capture a local Loctree tag or context-corpus entry and continue implementation.
- For scores of 0..4 (`abort`), note the score and continue without a memo.

## Schema contract

JSON output is pinned to `loctree.prism.v1` (see `schemas/loctree.prism.v1.schema.json`). Schema bump requires a new version string and an updated golden fixture in `loctree-rs/tests/fixtures/`. Consumers should fail closed if they see an unknown `schema_version`. See [references/flags.md](references/flags.md) for `with_aicx`, `no_aicx`, `aicx_project`, and `limit`.

## Anti-patterns

- Running `prism` with one task framing — it requires at least two to score overlap. The handler will return an error.
- Treating prism's English `recommendation` string as the gating signal. The signal is `total_score` → band → action keyword. The `recommendation` is for humans reading the markdown view.
- Requesting a review without checking the `abort` and `memo` outcomes.
- Re-running prism repeatedly during a single session. The result is stable for the snapshot; cache the band in conversation context and only re-run if the tree actually moved.
- Mutating the `loctree.prism.v1` schema in place. Bump to `v1.1` / `v2` and refresh the golden fixture — silent shape changes break consumers.
