# Loctree and AICX hooks

The Loctree hooks suggest commands for exploring a repository. The optional
AICX hooks restore recent conversation context after compaction.

## Install

Run the [installer](../scripts/install-ai-hooks.sh) from the repository root.
Have `loct`, Git, Python 3 and `jq` on your path. For conversation recall,
also install `aicx`. Use `make ai-hooks` for interactive setup or select one
package and client.

```sh
CLI=claude HOOKS=loctree ./scripts/install-ai-hooks.sh
CLI=codex HOOKS=aicx ./scripts/install-ai-hooks.sh
CLI=gemini HOOKS=loctree ./scripts/install-ai-hooks.sh
```

Choose `HOOKS=loctree` or `HOOKS=aicx` to update one package while keeping
the other. Use `HOOKS=all` for both. Restart the client after changing hooks.

| Client | Make target | What the installer sets up |
| --- | --- | --- |
| Claude Code | `make ai-hooks-claude` | Copies scripts to `~/.claude/hooks` and registers the Bash guard before tool use, Grep augmentation after tool use and the two compaction hooks. The optional suggestion script is copied alongside them. |
| Codex | `make ai-hooks-codex` | Registers two local marketplaces and installs `loctree-first@loctree-local` and `aicx-compact-recall@personal`. |
| Gemini | `make ai-hooks-gemini` | Copies the Loctree augmentation script to `~/.gemini/hooks` for `AfterTool`. The guard and conversation recall are unavailable. |
| All detected clients | `make ai-hooks-all` | Installs the packages supported by each client. |

For Codex, keep this checkout in place so the marketplace paths remain valid.
Check for registrations named `loctree-local` or `personal` before installing.
The installer replaces the registration for each selected package.

## Search suggestions

The shell guard reads `LOCTREE_FIRST_GUARD` from its environment.

- `advisory` is the guard's default. A repository-wide `grep` or `rg` search
  runs normally and gets a short list of related Loctree commands. Explicit
  file or subdirectory targets and `command rg` stay silent.
- `strict` blocks recognized in-repository content searches, including
  `command grep` and `command rg`. File listing, pipe filters and searches
  outside the repository remain available.
- `off` disables the guard.

For example, start Codex with `LOCTREE_FIRST_GUARD=strict codex` to enable
strict mode for that process. For Claude, check the registered
guard command in `~/.claude/settings.json`. A mode set directly in that
command overrides the environment. If your installer sets the command to
strict mode, run `AI_HOOKS_GUARD_MODE=advisory CLI=claude HOOKS=loctree ./scripts/install-ai-hooks.sh`
to select advisory mode. If the hook cannot determine the
repository or resolve a search target, it allows the command.

For example, replace `SessionModel` and the path with an identifier and
file from your project.

```sh
loct find SessionModel --where-symbol
loct occurrences SessionModel
loct body SessionModel
loct slice src/session.rs
loct impact src/session.rs
```

In advisory mode the following searches run without a suggestion. The first
two examples also work in strict mode because they list files or filter stdin.

```sh
rg --files
git status --short | grep '^ M'
rg -n 'exact literal' src/session.rs
command rg -n 'prose phrase' .
```

The Claude Grep hook adds context after a search. It records search patterns,
paths, result excerpts and Loctree output in `~/.claude/logs/loct-grep.log`.
Use `LOCT_HOOK_LOG_FILE` to change the destination.

## Existing Codex context adapters

The marketplace plugin runs the [shell guard](codex/loctree-marketplace/loctree-first/hooks/loctree-first-guard.py).
Installing it does not replace a separately configured
[context adapter](codex/loctree-marketplace/loctree-first/hooks/loct-codex-adapter.py).
If you maintain a local adapter, back up your copy and compare the files
before updating it. Keep the existing hook registrations.

The adapter can remind you once per session and repository to map the
project. With `--context` it uses `loct focus` on the containing directory
after a read and `loct impact` on the file after an edit. It considers
tracked files, including Markdown, in repositories with a source manifest
at the root. It skips recognized data roots and generated directories.

Context requests share a four-second budget on POSIX systems and require
a current snapshot. If context is missing, run `loct scan` from the project
root. The adapter will not start a scan for a file read.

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
python3 ai-hooks/codex/loctree-marketplace/loctree-first/hooks/loctree-first-guard.py --self-test
python3 ai-hooks/codex/aicx-marketplace/aicx-compact-recall/tests/test_hooks.py
```

After installing Claude recall, use `bash ~/.claude/hooks/aicx-recall-selftest.sh`.
If no extract exists, the self-test skips the successful recall case.
Run it again after compaction. The Codex installer runs the
[recall checks](codex/aicx-marketplace/aicx-compact-recall/README.md#install-and-verify)
for the installed plugin. A passing check cannot reload a running client.

## Report a missing query

Use the [public issue tracker](https://github.com/Loctree/loctree/issues).
Include `loct --version`, your OS, the exact command, a minimal reproducer,
expected and actual output, and snapshot scope and coverage. Remove secrets
and private paths. Keep conversation extracts and search logs local.
