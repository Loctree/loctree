# AI Hooks Runtime

This directory is the source of truth for the Loctree-first and AICX
continuity hooks installed by `scripts/install-ai-hooks.sh`.

The policy is deliberately asymmetric:

- Loctree is the first-choice instrument for symbols, dependencies, impact,
  architecture, and other structural questions.
- The guard has two modes (`LOCTREE_FIRST_GUARD`): **advisory** (default in
  every shipped copy — never blocks, never alters tool output) and **strict**
  (`=strict`, what our own product machines run — this installer wires it into
  Claude settings by default; `AI_HOOKS_GUARD_MODE=advisory` overrides).
- Advisory: only a broad repo-root search draws a note — it runs unchanged and
  the hook attaches a short Loctree recipe as additional context.
  `command grep ...` / `command rg ...` marks a deliberate broad search and
  draws no note. Raw `grep` and `rg` stay legitimate literal/detail lenses.
- Strict: zero fallback. Any in-repo content search is denied — including the
  `command` spelling — with the full loct recipe map and the
  `private contributor feedback (not exported)` feedback contract.
- In both modes pipe filters such as `git status | grep ...`, file listing
  (`rg --files`), stdin filters, and out-of-repo searches are never policed,
  and no tool output is ever mutated.
- A fallback that exposes a Loctree miss should be appended to
  `private contributor feedback (not exported)`.

This is supervision for expert operators, not a security boundary.

## The supervising-surgeon contract

An experimental hospital does not ask a surgeon to use a worse instrument out
of ritual obedience. It does require the surgeon to begin with the instrument
that gives the best sight, make an exceptional choice consciously, and report
the shape that the experimental instrument could not yet handle.

In shell terms:

```bash
# First choice: structural truth with curated context
loct find --literal 'SessionModel'
loct occurrences SessionModel
loct body SessionModel
loct slice src/session.rs

# Ordinary literal/detail work remains direct
rg --files -g '*.pdf'
rg -n 'exact literal' src/session.rs
grep -n 'exact literal' src/session.rs

# Deliberate broad repo-root text search
command rg -n 'prose phrase' .

# A downstream filter is ordinary shell composition and remains untouched
git status --short | grep '^ M'
```

In its shipped (advisory) default the guard always exits 0, stays silent on
malformed payloads or uncertain repository scope, and never rewrites a command
or its result — knowledge, not enforcement. On our own machines strict mode is
the supervising surgeon with teeth: the block message is itself the recipe
map, and a genuine loct gap goes to `private contributor feedback (not exported)` instead of a silent
grep fallback. `LOCTREE_FIRST_GUARD=0` silences the hook entirely.

## Packages

### Loctree-first

Claude receives:

- `loctree-first-guard.py` on `PreToolUse:Bash`;
- `loct-grep-augment.sh` on `PostToolUse:Grep`;
- `loct-smart-suggest.sh` as the suggestion payload.

Codex receives the versioned `loctree-first@loctree-local` plugin from:

```text
ai-hooks/codex/loctree-marketplace/
```

The marketplace lives inside this repository, so moving the workspace does not
leave `~/.codex/config.toml` pointing at a dead legacy checkout.

#### Previously adopted Codex context adapter

`loctree-first/hooks/loct-codex-adapter.py` now owns the previously untracked
adopted adapter, recovered from the installed payload with SHA-256
`04327c68892542c9319393c259078ecbd6ba9f245fad4a1f18874553f8677bb9`.
It is **not** byte-identical to `loctree-first-guard.py`: the latter is the
separate shipped marketplace guard and is unchanged. The installed adoption
README's byte-parity claim is false for that recovered payload.

The adapter retains its session-scoped reminder, parsing and structural receipts.
Automatic context requires an existing tracked target and a source manifest at
its Git root; canonical home/configured data roots, untracked artifacts and
generated directories are skipped. A source package with the same basename
elsewhere remains eligible. Tracked Markdown remains eligible. Reads use
directory `focus`, edits use file `impact`, both with
`--no-scan --fail-stale --quiet`. Directory context is deliberate: legacy slice
does not carry those flags in stable 0.15.1, and `context FILE` materializes a
repository atlas. Directory focus is a temporary compatibility boundary until
the repaired engine is adopted; this is not file-specific slice augmentation.
No download, watch or cold-scan fallback is allowed. A shared four-second budget
terminates and reaps the owned POSIX process group, including wrapper children;
unsupported platforms skip augmentation. Missing/stale snapshots are not setup
requests: an explicit foreground `loct scan` is a separate user action.

No global installation or registry rewrite accompanies this source repair.
`scripts/install-ai-hooks.sh` installs the marketplace plugin, not this adopted
payload. For an **existing** adopted adapter, `scripts/adopt-codex-context.py`
defaults to dry-run and requires both exact current and source SHA-256 values:

```bash
python3 scripts/adopt-codex-context.py \
  --destination ~/.codex/hooks/loctree-adopted/loct-codex-adapter.py \
  --expect-current-sha256 CURRENT_SHA256 --expect-source-sha256 SOURCE_SHA256
# Add --apply only after verifying the receipt. A content-addressed backup is kept.
```

This changes one payload only and preserves all hook registries, AICX hooks and
other files. It refuses mismatched hashes and symlinks; it does not claim hostile
concurrent-filesystem protection. Adoption is a separate runtime acceptance step.

Gemini receives the proven Loctree augmentation payload. The advisory lifecycle
guard is not installed there until its hook semantics are verified.

### AICX compact recall

Claude receives the protected runtime pair:

- `PreCompact` -> `aicx-precompact.sh`;
- `PostCompact` -> `aicx-postcompact.sh`;
- `aicx-recall-selftest.sh` as the verification gate.

Codex receives `aicx-compact-recall@personal` from:

```text
ai-hooks/codex/aicx-marketplace/
```

Its lifecycle is intentionally different:

- `PreCompact` extracts the exact Codex transcript file;
- `SessionStart` matched only on `compact` injects bounded recall;
- literal `PostCompact` is forbidden because its stdout is not the supported
  model-context path in Codex.

The installer runs the packaged `doctor.sh` and refuses to call the Codex AICX
installation healthy when source, installed plugin, registry, extraction, or
recall fails.

AICX continuity is not installed for Gemini yet. The installer says so loudly
instead of manufacturing a hook whose output path has not been proven.

## Legacy Memex hard cut

The following payloads are removed from this package and cleaned from hook
registrations owned by the old installer:

```text
memex-context.sh
memex-startup.sh
memory-on-compact.sh
```

`HOOKS=memex` fails with an explicit migration message. It does not silently
mean AICX, because silent compatibility would blur which continuity mechanism
is actually running.

The installer does not remove an independently configured `rust-memex` MCP
server. That is a separate product decision, not hook-package cleanup.

## Installation

Interactive:

```bash
make ai-hooks
```

All proven hooks for one runtime:

```bash
make ai-hooks-claude
make ai-hooks-codex
```

All detected runtimes:

```bash
make ai-hooks-all
```

Direct package selection:

```bash
CLI=claude HOOKS=loctree ./scripts/install-ai-hooks.sh
CLI=claude HOOKS=aicx ./scripts/install-ai-hooks.sh
CLI=codex HOOKS=all ./scripts/install-ai-hooks.sh
```

`HOOKS` accepts `loctree`, `aicx`, or `all`. Selective installation preserves
the other live package and always removes only the obsolete Memex hook files
and registrations.

Running agents must be restarted or resumed after installation. Hook registries
are not assumed to hot-reload.

## Verification

Fast isolated contract suite:

```bash
python3 -m unittest -v tests.test_ai_hooks
```

The suite proves:

- advisory: a repo-wide first-choice grep runs and carries the Loctree recipe
  context; explicit `command grep`/`command rg` and pipe grep pass silently;
- strict: in-repo searches (bare, file-target, and `command`-prefixed) are
  denied with the recipe map, while pipes, file listing, and out-of-repo
  searches stay allowed;
- the installer registers the Claude guard with `LOCTREE_FIRST_GUARD=strict`;
- a clean-HOME install preserves unrelated hooks;
- selective package installation preserves the other package;
- legacy Memex payload and registrations disappear;
- Codex installation uses versioned local marketplaces.

The AICX plugin carries its own fixtures and lifecycle tests. For the live
operator runtime, the final gate is:

```bash
~/plugins/aicx-compact-recall/scripts/doctor.sh
```

Do not bypass that doctor for a real installation. The
`AI_HOOKS_SKIP_DOCTOR=1` switch exists only for isolated installer tests whose
temporary HOME has no real session corpus or Codex registry.

## Runtime feedback

Append Loctree misses and awkward fallback cases to:

```text
private contributor feedback (not exported)
```

Crash and code-signing truth belongs in the evidence cone too. On macOS, inspect
`~/Library/Logs/DiagnosticReports/*.ips` before reducing a process death to a
generic startup failure. A sysdump is runtime testimony: exception class,
termination namespace, faulting thread, binary image, and timestamp are stronger
than folklore.

𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by vetcoders.
