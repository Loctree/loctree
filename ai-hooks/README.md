# Loctree and AICX hooks

The Loctree hooks suggest commands for exploring a repository. The optional
AICX hooks restore recent conversation context after compaction.

## Install

Run the [installer](../scripts/install-ai-hooks.sh) from the repository root.
Use `make ai-hooks` for interactive setup or select one package and client.

```sh
CLI=claude HOOKS=loctree ./scripts/install-ai-hooks.sh
CLI=codex HOOKS=aicx ./scripts/install-ai-hooks.sh
CLI=gemini HOOKS=loctree ./scripts/install-ai-hooks.sh
```

Set `HOOKS=all` to request both packages. Gemini supports Loctree augmentation
only. Restart the client after changing hooks.

The installer updates Claude settings and copies scripts under `~/.claude/hooks`.
For Codex, it registers local marketplaces and installs the selected plugins.
Keep the checkout in place so the marketplace paths remain valid. Check for
existing marketplaces named `loctree-local` or `personal` before installation,
as the installer replaces registrations with those names.

## Search suggestions

The shell guard reads `LOCTREE_FIRST_GUARD` from its environment.

- `advisory` is the guard's default. A repository-wide `grep` or `rg` search
  runs normally and gets a short list of related Loctree commands. Explicit
  file or subdirectory targets and `command rg` stay silent.
- `strict` blocks recognized in-repository content searches, including
  `command grep` and `command rg`. File listing, pipe filters and searches
  outside the repository remain available.
- `off` disables the guard.

Set the variable before starting Codex. For Claude, check the registered
guard command in `~/.claude/settings.json`. A mode set directly in that
command overrides the environment. If the hook cannot determine the
repository or resolve a search target, it allows the command.

For example, replace `SessionModel` and the path with an identifier and
file from your project.

```sh
loct occurrences SessionModel
loct slice src/session.rs
loct impact src/session.rs
```

The Claude Grep hook adds context after a search. It records search patterns,
paths, result excerpts and Loctree output in `~/.claude/logs/loct-grep.log`.
Use `LOCT_HOOK_LOG_FILE` to change the destination.

## Conversation recall

Claude runs `aicx-precompact.sh` before compaction and `aicx-postcompact.sh`
afterwards. The [Codex plugin](codex/aicx-marketplace/aicx-compact-recall/README.md)
restores context on `SessionStart` with the `compact` matcher. Both clients
need `aicx` and `jq`. The hooks write local extracts under `~/.aicx/extracts`
and temporary digest files under `/tmp/aicx-recall`. These can contain
conversation content.

The legacy `HOOKS=memex` selection is unsupported. Select `HOOKS=aicx`
for conversation recall. Installing it removes the old Memex hook files
and registrations from Claude.

## Verify

Run the isolated tests from the repository root.

```sh
python3 tests/test_ai_hooks.py
python3 ai-hooks/codex/aicx-marketplace/aicx-compact-recall/tests/test_hooks.py
```
