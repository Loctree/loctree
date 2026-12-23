# CI command guide

Run Loctree from the checkout root. The [GitHub Actions example](../ci/README.md)
shows how to install the CLI and enforce an import rule. The same commands
work in a shell job on another CI service.

## Choose a report

| Command | What the job receives |
| --- | --- |
| `loct scan` | A saved snapshot for subsequent queries. |
| `loct findings` | A short, human-readable report. |
| `loct findings --summary` | JSON with top-level `files`, `loc`, `health_score`, `dead_parrots`, `duplicate_groups` and `cycles` fields, among others. |
| `loct findings --json` | Full JSON with a `summary` object and detailed findings. |
| `loct agent` | A fresh analysis and one JSON bundle on stdout. Its score is under `summary.health_score`. It also saves `agent.json`. |
| `loct auto` | A scan and cached reports, including `findings.json`, `agent.json` and `manifest.json`. Use a report command above for JSON on stdout. |
| `loct lint --sarif` | SARIF on stdout for a code scanning tool. |

Use the same report command for each run of a score-based check. The
findings and agent reports can produce different scores for the same
checkout. An empty analysis can also yield a null score.

## Decide when to fail

A successful report command can return zero even when it lists issues.
For example, `loct dead --json` returns an array of candidates and
`loct cycles --json` returns an object with `classifiedCycles`. Neither
command accepts `--fail`.

To fail a job on dead exports, breaking cycles or structural cycles, use
`jq` to test the summary. Pick the categories that matter for your
project. A structural cycle alone does not establish a runtime failure.

```sh
set -eu
loct findings --summary > summary.json
jq -e '
  .files > 0 and
  .dead_parrots == 0 and
  .cycles.breaking == 0 and
  .cycles.structural == 0
' summary.json
```

Here `jq -e` returns a nonzero status if the check fails. For a score
threshold, define the threshold in your job and pass it to `jq`.
The variable below belongs to the shell script.

```sh
set -eu
min_score=70
loct findings --summary > summary.json
jq -e --argjson min "$min_score" '
  .health_score | type == "number" and . >= $min
' summary.json
```

## Exit statuses

Interpret the status together with the command and its diagnostics.

| Command | Status | Meaning |
| --- | --- | --- |
| `loct lint --fail` | 0 | Lint completed without error-level findings. |
| `loct lint --fail` | 1 | An error-level finding failed the check. Other command errors can also return 1. |
| `loct lint --policy PATH --fail` | 2 | For example, the requested policy file does not exist. |
| `loct snapshot-path --json` | 0 | The snapshot exists. |
| `loct snapshot-path --json` | 2 | The path was resolved but the snapshot is missing. |

## Snapshot reuse

For a new checkout, run `loct scan` first. The default snapshot uses SQLite.
Use `loct snapshot-path --json` to inspect its location and format instead
of assuming a fixed path inside the checkout. For a portable copy, run
`loct snapshot export snapshot.json`.

To choose a cache directory, set `LOCT_CACHE_DIR` to the same absolute path
for the scan and subsequent queries. Keep the directory outside the
source tree. A package manager's download cache is separate from the
Loctree snapshot.

If a job requires a previously saved snapshot, check for it explicitly
before querying. The first command checks existence. The second rejects
stale data when the source has changed.

```sh
set -eu
loct snapshot-path --json
loct findings --summary --fail-stale
```

To rebuild during a query, use `loct findings --summary --fresh` instead.
See the [command reference](../cli/commands.md) for additional options.
