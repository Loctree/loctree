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

Check the snapshot commit and the coverage counts before relying on an
absence. For intent records, current, superseded and disputed describe the
lifecycle. Verified, unverified and refuted describe the supporting evidence.
