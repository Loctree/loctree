# Run Loctree in CI

Use `loct lint --fail` to block changes that violate an error-level rule.
Use `loct findings --summary` to collect counts for a separate check.

## GitHub Actions

Save this workflow as `.github/workflows/loctree.yml`. It scans the checkout,
prints a compact JSON summary and runs structural lint. Each command runs
in its own step so a failure stops the job.

```yaml
name: Loctree
on: [push, pull_request]
permissions:
  contents: read

jobs:
  analyze:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
        with:
          node-version: 22
      - run: npm install -g @loctree/loctree@0.17.3
      - run: loct scan
      - run: loct findings --summary
      - run: loct lint --fail
```

## Enforce an import rule

To prevent files under `src/views/` from importing files under `src/db/`
directly, save this rule in `.loctree/policy.toml` and commit it with the
project. Adapt both patterns to your directory layout.

```toml
[[forbid_import]]
id = "no-direct-db"
from_glob = "src/views/**"
to_glob = "src/db/**"
severity = "error"
```

Loctree loads this file automatically if present. To require the policy
file, use `loct lint --policy .loctree/policy.toml --fail` in the last
step. A missing explicit policy makes the command fail.

## Save a report

Choose the format your CI system accepts. For example, generate a
SARIF file and configure your runner to collect it even if the step fails.

```sh
loct lint --fail --sarif > loctree.sarif
```

For JSON field names, cache handling and exit statuses, see the
[CI command guide](../integrations/ci-cd.md).
