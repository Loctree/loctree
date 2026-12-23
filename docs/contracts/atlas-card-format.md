# Context atlas files

Run `loct context` and open `manifest.md` in the printed atlas directory.
The manifest records the checkout, snapshot, reading order and domain owners.
The Markdown cards summarize the corresponding `.full.json` files.

| Card | Contents |
| --- | --- |
| 00-core-map | Repository identity, freshness and suggested commands |
| 01-structural-map | Dependencies, consumers and reachability |
| 02-runtime-map | Entrypoints and environment variables |
| 03-intent-map | Recorded decisions and evidence when available |
| 04-verification-gates | Candidate tests and build commands |
| 05-risk-register | Cache health and gaps in coverage |

## Reachability

Use the structural map to trace import paths and the runtime map to check
entry points. Check the snapshot revision and coverage before concluding
that a symbol is unreachable.

## Intent evidence

The intent card distinguishes a record’s status from the evidence behind
it. A check mark indicates a current recommendation, a slashed circle marks
a superseded one and a cross warns against following it. The evidence
markers are `[V]` for verified, `[U]` for unverified and `[R]` for refuted.
