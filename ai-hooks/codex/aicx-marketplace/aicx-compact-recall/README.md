# AICX Compact Recall for Codex

The plugin saves the current conversation before compaction. When the client
resumes, it supplies the latest request, the last response and recent turns.

## Install and verify

Follow the [hook installation instructions](../../../README.md). Select
`CLI=codex HOOKS=aicx`. Start a fresh Codex process after installing or
upgrading and review the hooks in `/hooks`.

To run the isolated fixtures from this plugin directory, use

```sh
python3 tests/test_hooks.py
```

For an installed plugin, run `bash scripts/doctor.sh`. The script checks
the installed version and hook registry and copies the latest local Codex
transcript into a temporary directory to exercise extraction. Use `AICX_BIN`
to select a particular executable.

## How recall works

`PreCompact` reads the transcript path provided by Codex. It invokes AICX on
that file only. It records the path and byte count in a freshness file beside
the extract. `SessionStart` with matcher `compact` reads the extract and
emits the digest. The latest request comes first so it fits early in a
truncated preview.

Codex may append events between the two hooks. The recall hook allows file
growth and checks for a changed path or a smaller transcript when those
values are available. It consumes the freshness file after emitting the
digest. If the file is absent, recall reports a degraded state. Check
`~/.aicx/state` for extraction diagnostics.
