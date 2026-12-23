# Environment variable precedence

The ranking estimates which source wins at deployment. Verify the effective value in the running process.

## What we never do

We never decode encrypted/sealed payloads, even when local keys could in
principle do it. SealedSecret, SOPS, `ENC[AES256_GCM,...]` blobs surface as
`ValuePresence::Encrypted { marker }` — operators can see the file is
present, can see how old it is, and can compare against fresher plain
declarations, but the content stays opaque. This is by design: env-truth
is a read-only audit and decoded values would leak through any output
channel (stdout, logs, agent context packs, CI artifacts).

## Default precedence table

You can override the default ranking in `.loctree/config.toml`.

| Rank | `EnvSourceKind`                  | What it represents                                      |
|-----:|----------------------------------|---------------------------------------------------------|
| 100  | `sealed_secret`                  | bitnami SealedSecret, applied last in deploy chain      |
|  95  | `external_secret`                | External Secrets Operator                               |
|  92  | `k8s_secret_string_data`         | k8s `Secret.stringData` (plain value)                   |
|  90  | `k8s_secret`                     | k8s `Secret.data` (base64, never decoded)               |
|  85  | `k8s_deployment_env`             | container `env:` literal in Deployment / StatefulSet    |
|  82  | `k8s_deployment_env_from`        | container `envFrom:` reference                          |
|  80  | `k8s_config_map`                 | `ConfigMap.data` env entry                              |
|  78  | `sops_file`                      | SOPS-encrypted file (presence + age only)               |
|  65  | `helm_values`                    | Helm `values*.yaml` env block                           |
|  50  | `docker_compose`                 | docker-compose `environment:` literal                   |
|  45  | `docker_compose_env_file`        | docker-compose `env_file:` resolved entries             |
|  40  | `dockerfile`                     | Dockerfile `ENV` directive                              |
|  35  | `npm_script`                     | `package.json` script with `KEY=value` prefix           |
|  30  | `dot_env`                        | `.env` (base; refined per filename — see below)         |
|  20  | `github_actions_secret`          | `${{ secrets.X }}` reference                            |
|  15  | `github_actions_env`             | `.github/workflows/*.yml` `env:` block                  |
|  12  | `tauri_conf`                     | `tauri.conf.json` env-related field (best-effort)       |
|   8  | `env_rc`                         | `.envrc` (direnv shell-level override)                  |

### Dotenv file-name refinement

Within `dot_env` we further differentiate by file name (the base rank 30
adjusts up or down):

| Suffix                          | Adjustment | Reasoning                          |
|---------------------------------|------------|------------------------------------|
| `.env.example` / `.env.template`/ `.env.sample` | rank 5      | Intent only — not a real value      |
| `.env.production` / `.env.prod` | +8 → 38    | Higher precedence in prod deploys  |
| `.env.staging` / `.env.stage`   | +4 → 34    | Mid-tier                           |
| `.env`                          | 30         | Default                            |
| `.env.local`                    | -5 → 25    | Local-only override                |
| `.env.test` / `.env.dev`        | -8 → 22    | Test/dev overrides                 |

## Override via `.loctree/config.toml`

Per-repo customization. Unknown keys log a warning and are ignored.

```toml
[env_truth]
precedence = { sealed_secret = 50, dot_env = 99 }
stale_threshold_days = 14
```

Effect: this repo treats `.env` as authoritative (rank 99) and SealedSecret
as advisory (rank 50). Useful for monorepos where dotenv files ship with
the deploy artifact and SealedSecrets are decorative.

`stale_threshold_days` sets the minimum age delta (in days) before a
`stale-overrides-fresh` warning fires. The CLI `--stale-threshold-days` flag
takes precedence over this config value; the hardcoded default is 7 days.

## How Loctree finds environment variable reads

Loctree combines shell, Python and Make reads from
`semantic_facts.env_contracts` with a scan of Rust source files.

| Rust pattern | Example | Key format |
|---|---|---|
| Environment API | `std::env::var("APP_PORT")` | Uppercase string literal |
| Helper with `env` in its name | `env_bool("DEBUG", false)` | Uppercase string literal |
| `const` or `static` binding with `ENV`, `KEY`, `SETTING` or `VAR` in its name | `const CONFIG_KEYS: &[&str] = &["APP_PORT"]` | Uppercase string literal with at least one underscore |

The scanner skips calls that set a child process environment with
`.env(...)` or `.envs(...)`. It also skips helpers whose names contain a
write operation such as `set`, `remove` or `clear` as a separate segment.
For example, `set_env_var` writes a value, while `env_settings` may read one.

If a call spans lines, the scanner checks the next line for the key and
records the read on the line where the call starts. Comments and strings
can match these patterns. A match does not prove that the code runs.

### Checking coverage

Check `source_reads` in JSON or **Read-side coverage** in Markdown before
removing a variable. This section lists the patterns checked, files opened
and read sites found. A null value means the scanner had no snapshot to
enumerate files. A count of zero means it ran and found no matching reads.

## Authority labeling

Every declaration emits an `authority: AuthorityLabel`:

- `RepoVerified` — the file exists and was read from disk this scan.
- `SemanticGuess` — the precedence rank is heuristic (always for env-truth).
- `StaleOrUnknown` — declaration appears via `orphan_reads` (read site
  exists in `semantic_facts.env_contracts` but no source file declared it).

Verify the resolution order before acting on a `SemanticGuess`.

## Stale-overrides-fresh threshold

Loctree warns when the highest-ranked source is older than a lower-ranked
source by at least `stale_threshold_days` (7 days by default).

If the highest-ranked source is a SealedSecret, SOPS or ExternalSecret,
Loctree also checks for a newer plain value at any lower rank. The
`SealedSecretSuspectedStale` warning can indicate that the encrypted
value still in use predates a credential change.

## Scope

The analysis examines files in one repository. It does not retrieve live
process variables, query external secret stores or rotate credentials.

## Output discipline

JSON schema is pinned at version `"1.2"`. Additive fields are minor;
breaking changes are major (`"2.0"`). Fields consumers can rely
on:

- top-level: `schema_version`, `generated_at`, `roots`, `declarations`,
  `orphan_reads`, `template_drift` (1.1), `source_reads` (1.2), `summary`.
- per-declaration: `name`, `sources` (sorted descending by `precedence_rank`),
  `reads`, `precedence_warnings`, `authority`.
- `value_present.kind` discriminator: `plain` / `encrypted` / `env_from` /
  `secret` / `empty`.

Run `loct env-truth --md > ENV.md` to save the Markdown report.
