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
to select a particular executable. The doctor checks both the source and
installed payloads. When the versions match, it compares their files.
If the check reports a mismatch, reinstall from the intended checkout.
Restart Codex before relying on the updated hooks in a running session.

## How recall works

`PreCompact` reads the transcript path provided by Codex. It invokes AICX on
that file only with `aicx extract codex --file "$transcript_path" --conversation`.
If the path is missing, the hook skips extraction. It never searches all
sessions for a replacement. It records the path and byte count in a freshness file beside
the extract. `SessionStart` with matcher `compact` reads the extract and
emits the digest. The latest request comes first so it fits early in a
truncated preview. Keep the `compact` matcher so ordinary session starts
receive no recall. Codex uses this event to deliver context to the model.
Registering the script only as `PostCompact` loses that delivery.

Codex may append events between the two hooks. The recall hook allows file
growth and checks for a changed path or a smaller transcript when those
values are available. It consumes the freshness file after emitting the
digest to prevent replay. If the extract or its `.freshness.json` file is
missing, recall reports a degraded state. Check `~/.aicx/state` for extraction
diagnostics and consult the original transcript before resuming earlier work.

The digest and its local files may contain conversation content. Keep those
files private. When cleaning a local installation, retain the enabled plugin
and its hook registrations if you still need recall.
