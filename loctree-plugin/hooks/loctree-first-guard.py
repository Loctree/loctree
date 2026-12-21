#!/usr/bin/env python3
"""Teach structural repo mapping Loctree-first without policing text work.

Two modes, selected by LOCTREE_FIRST_GUARD:

- **advisory** (default, the only mode shipped to external users): the hook
  never blocks a command and never alters its result. When a standalone
  grep/rg sweeps the entire git repository containing the session cwd — the
  one shape that usually stands in for a structural question — it lets the
  command run and attaches a short Loctree recipe as extra context. File
  listing, explicit file targets, explicit subdirectory targets, searches
  outside that repo, downstream pipe filters, and ``command grep`` /
  ``command rg`` (a deliberate broad search) draw no note at all.
- **strict** (LOCTREE_FIRST_GUARD=strict; what our own product machines run,
  wired by scripts/install-ai-hooks.sh): zero fallback. Any grep/rg whose
  resolved target lies inside the guarded repo is denied — including the
  ``command``-prefixed spelling — with the full loct recipe map and the
  public GitHub issue feedback contract. Each segment is judged from its
  effective directory (``cd DIR &&``, ``--dir``, path-like ``-C``) and its
  target paths. Pipe filters, file listing (rg --files), stdin filters,
  ``/tmp``, ``~/internal-artifacts``, ``~/.cargo``, sibling repos, and
  unresolvable subshell or variable forms stay allowed (fail open).

LOCTREE_FIRST_GUARD=0 (or "off") disables the hook entirely. Any parsing
uncertainty stays silent/fails open in both modes: this is workflow doctrine,
not a security boundary.
"""

import glob as globmod
import json
import os
import re
import shlex
import sys


GREP_RE = re.compile(r"(grep|rg|egrep|fgrep)\b")
DELIBERATE_FALLBACK_RE = re.compile(r"command\s+(grep|rg|egrep|fgrep)\b")
PREFIX_RE = re.compile(r"^(sudo\s+|env(\s+\w+=\S*)*\s+)+")
_HEREDOC_WORD_STOP = frozenset(" \t\n\r;&|<>(){}")


def _read_heredoc_delim(command, index):
    """Parse `<<[-][quote]DELIM[quote]` at `index`. Return None when it is not a heredoc."""
    length = len(command)
    if index + 1 >= length or command[index + 1] != "<":
        return None
    if index + 2 < length and command[index : index + 3] == "<<<":
        return None
    cursor = index + 2
    strip_tabs = False
    if cursor < length and command[cursor] == "-":
        strip_tabs = True
        cursor += 1
    while cursor < length and command[cursor] in " \t":
        cursor += 1
    if cursor >= length:
        return None
    if command[cursor] in "'\"":
        quote = command[cursor]
        cursor += 1
        start = cursor
        while cursor < length and command[cursor] != quote:
            cursor += 1
        delim = command[start:cursor]
        if cursor < length:
            cursor += 1
        return delim, strip_tabs, cursor
    if command[cursor] == "\\" and cursor + 1 < length:
        start = cursor + 1
        cursor += 2
        while cursor < length and command[cursor] not in _HEREDOC_WORD_STOP:
            cursor += 1
        return command[start:cursor], strip_tabs, cursor
    start = cursor
    while cursor < length and command[cursor] not in _HEREDOC_WORD_STOP:
        cursor += 1
    delim = command[start:cursor]
    if not delim:
        return None
    return delim, strip_tabs, cursor


def _consume_heredoc_body(command, start, delim, strip_tabs):
    """Skip one heredoc body starting at `start`. Return the index after the closer."""
    length = len(command)
    cursor = start
    while cursor <= length:
        newline = command.find("\n", cursor)
        line = command[cursor:] if newline == -1 else command[cursor:newline]
        if line.endswith("\r"):
            line = line[:-1]
        candidate = line.lstrip("\t") if strip_tabs else line
        if candidate == delim:
            return length if newline == -1 else newline + 1
        if newline == -1:
            return length
        cursor = newline + 1
    return length


def split_command_segments(command):
    """Split on unquoted `&&`, `;`, and newlines; skip heredoc bodies.

    Quote-blind `re.split(r"&&|;|\\n")` cut commit messages and heredoc
    contents, which produced false positives. Any parse error fail-opens
    to a single segment (the original command).
    """
    try:
        return _split_command_segments(command)
    except Exception:
        return [command]


def _split_command_segments(command):
    segments = []
    buf = []
    index = 0
    length = len(command)
    in_single = False
    in_double = False
    pending = []

    def flush():
        text = "".join(buf)
        buf.clear()
        if text.strip():
            segments.append(text)

    while index < length:
        char = command[index]
        if in_single:
            buf.append(char)
            if char == "'":
                in_single = False
            index += 1
            continue
        if in_double:
            buf.append(char)
            if char == "\\" and index + 1 < length:
                buf.append(command[index + 1])
                index += 2
                continue
            if char == '"':
                in_double = False
            index += 1
            continue
        if char == "'":
            in_single = True
            buf.append(char)
            index += 1
            continue
        if char == '"':
            in_double = True
            buf.append(char)
            index += 1
            continue
        if char == "\\" and index + 1 < length:
            buf.append(char)
            buf.append(command[index + 1])
            index += 2
            continue
        if char == "<":
            parsed = _read_heredoc_delim(command, index)
            if parsed is not None:
                delim, strip_tabs, new_index = parsed
                pending.append((delim, strip_tabs))
                buf.append(command[index:new_index])
                index = new_index
                continue
        if char == "&" and index + 1 < length and command[index + 1] == "&":
            flush()
            index += 2
            continue
        if char == ";":
            flush()
            index += 1
            continue
        if char in "\n\r":
            flush()
            if char == "\r" and index + 1 < length and command[index + 1] == "\n":
                index += 1
            body_start = index + 1
            if pending:
                for delim, strip_tabs in pending:
                    body_start = _consume_heredoc_body(
                        command, body_start, delim, strip_tabs
                    )
                pending.clear()
                index = body_start
            else:
                index += 1
            continue
        buf.append(char)
        index += 1
    flush()
    return segments


def pipeline_head(segment):
    """Return the pipeline producer: text before the first unquoted `|`."""
    try:
        return _pipeline_head(segment)
    except Exception:
        return segment


def _pipeline_head(segment):
    index = 0
    length = len(segment)
    in_single = False
    in_double = False
    while index < length:
        char = segment[index]
        if in_single:
            if char == "'":
                in_single = False
            index += 1
            continue
        if in_double:
            if char == "\\" and index + 1 < length:
                index += 2
                continue
            if char == '"':
                in_double = False
            index += 1
            continue
        if char == "'":
            in_single = True
            index += 1
            continue
        if char == '"':
            in_double = True
            index += 1
            continue
        if char == "\\" and index + 1 < length:
            index += 2
            continue
        if char == "|":
            nxt = segment[index + 1] if index + 1 < length else ""
            if nxt in "|&":
                index += 2
                continue
            return segment[:index]
        index += 1
    return segment
FILE_LIST_FLAGS = {"--files"}

# grep/rg flags that consume the NEXT token as their argument. Without the
# skip that argument would be misread as the pattern (shifting the real
# pattern into the targets) or as a search target.
ARG_FLAGS = {
    "-e",
    "--regexp",
    "-f",
    "--file",
    "-m",
    "--max-count",
    "-A",
    "--after-context",
    "-B",
    "--before-context",
    "-C",
    "--context",
    "-g",
    "--glob",
    "--iglob",
    "-t",
    "--type",
    "-T",
    "--type-not",
    "--include",
    "--exclude",
    "--exclude-dir",
    "-d",
    "--directories",
    "-D",
    "--devices",
}

# Flags that supply the PATTERN themselves; every bare positional is then a
# target. Otherwise the FIRST bare positional is the pattern, never a target.
PATTERN_FLAGS = {"-e", "--regexp", "-f", "--file"}


def repo_root(path: str):
    """Return the nearest ancestor containing .git, or None."""
    try:
        candidate = os.path.realpath(os.path.expanduser(path))
        if not os.path.isdir(candidate):
            candidate = os.path.dirname(candidate)
        while True:
            if os.path.exists(os.path.join(candidate, ".git")):
                return candidate
            parent = os.path.dirname(candidate)
            if parent == candidate:
                return None
            candidate = parent
    except Exception:
        return None


DIR_OVERRIDE_FLAGS = {"--dir", "--directory"}


def _unresolved_token(token: str) -> bool:
    """True when expansion still hides a variable, backtick, or subshell."""
    expanded = os.path.expanduser(os.path.expandvars(token))
    return "$" in expanded or "`" in expanded or "$(" in token


def _expand_token(token: str) -> str:
    return os.path.expanduser(os.path.expandvars(token))


def _is_context_count(token: str) -> bool:
    return bool(re.fullmatch(r"\d+", token))


def _looks_like_path(token: str) -> bool:
    """A directory operand, not grep/rg's numeric ``-C`` context count."""
    if not token or token == "-":
        return False
    if token.startswith("-") and not token.startswith("~"):
        return False
    if _is_context_count(token):
        return False
    return True


def _exempt_search_root(path: str) -> bool:
    """``/tmp``, ``~/internal-artifacts``, and ``~/.cargo`` are never the guarded repo."""
    try:
        real = os.path.realpath(path)
    except Exception:
        return False
    home = os.path.realpath(os.path.expanduser("~"))
    roots = [
        os.path.realpath("/tmp"),
        os.path.realpath("/private/tmp"),
        os.path.realpath("/var/tmp"),
        os.path.join(home, "internal-artifacts"),
        os.path.join(home, ".cargo"),
    ]
    for root in roots:
        if real == root or real.startswith(root + os.sep):
            return True
    return False


def grep_scope(head: str, cwd: str, relative_base_known: bool = True):
    """Return (command, targets, recursive, search_root), or None.

    ``search_root`` is a ``--dir`` / path-like ``-C`` override. Relative
    targets resolve against that root when it is set, otherwise against
    ``cwd``. An uncertain cwd fail-opens unless every target is absolute
    or an explicit directory override names the search.
    """
    try:
        tokens = shlex.split(head)
    except ValueError:
        return None

    command_name = os.path.basename(tokens[0]) if tokens else ""
    if command_name == "rg" and any(token in FILE_LIST_FLAGS for token in tokens[1:]):
        return None
    raw_targets = []
    unresolved_target = False
    unresolved_root = False
    recursive = False
    search_root = None
    # The pattern is an argument, never a target: `grep -c . file` counts
    # every character of `file` — its `.` must not be read as "the repo
    # root" just because the path happens to exist (2026-09-28 field
    # false-positive).
    pattern_consumed = any(
        token in PATTERN_FLAGS or token.split("=", 1)[0] in PATTERN_FLAGS
        for token in tokens[1:]
    )
    skip_next = False
    tokens_tail = tokens[1:]
    index = 0
    while index < len(tokens_tail):
        token = tokens_tail[index]
        if skip_next:
            skip_next = False
            index += 1
            continue
        flag = token.split("=", 1)[0]
        value = token.split("=", 1)[1] if "=" in token else None
        if token in ("-r", "-R", "--recursive") or (
            token.startswith("-")
            and not token.startswith("--")
            and ("r" in token[1:] or "R" in token[1:])
        ):
            recursive = True
        if token.startswith("-") and token != "-":
            path_like_c = flag == "-C" and (
                (value is not None and _looks_like_path(value))
                or (
                    value is None
                    and index + 1 < len(tokens_tail)
                    and _looks_like_path(tokens_tail[index + 1])
                    and (
                        "/" in tokens_tail[index + 1]
                        or tokens_tail[index + 1].startswith(("~", ".", "/"))
                    )
                )
            )
            if flag in DIR_OVERRIDE_FLAGS or path_like_c:
                if value is None:
                    if index + 1 >= len(tokens_tail):
                        return None
                    value = tokens_tail[index + 1]
                    index += 1
                if _unresolved_token(value):
                    unresolved_root = True
                else:
                    search_root = _expand_token(value)
                index += 1
                continue
            if flag in ARG_FLAGS:
                if "=" not in token:
                    skip_next = True
                index += 1
                continue
            index += 1
            continue
        if token == "-":
            # stdin marker, not a filesystem target
            index += 1
            continue
        if not pattern_consumed:
            pattern_consumed = True
            index += 1
            continue
        # 2026-11-01 field false-positive: `$f`, `${VAR}`, `$(...)`, and
        # backticks are not paths. Expand through the environment, and never
        # join an unresolved token onto cwd — that mapped every out-of-repo
        # `$f` onto the working tree, and strict mode blocked it.
        if _unresolved_token(token):
            unresolved_target = True
            index += 1
            continue
        raw_targets.append(_expand_token(token))
        index += 1

    if unresolved_root:
        return None
    # Every explicit target was indeterminate. Fail open: an empty list must
    # not fall through to the working directory (that re-blocks `rg` on a
    # target this guard refused to judge).
    if not raw_targets and unresolved_target:
        return None
    if not relative_base_known and search_root is None:
        if not raw_targets or any(not os.path.isabs(item) for item in raw_targets):
            return None
    if (
        not raw_targets
        and search_root is None
        and not recursive
        and command_name != "rg"
    ):
        return None

    base = cwd
    if search_root is not None:
        if not os.path.isabs(search_root):
            if not relative_base_known:
                return None
            search_root = os.path.abspath(os.path.join(cwd, search_root))
        else:
            search_root = os.path.abspath(search_root)
        base = search_root

    targets = []
    for expanded in raw_targets:
        candidate = expanded if os.path.isabs(expanded) else os.path.join(base, expanded)
        if any(character in candidate for character in "*?["):
            matches = globmod.glob(candidate)[:8]
            # An unmatched glob still says WHERE the search points; keep the
            # literal path so the judgment stays on that location.
            targets.extend(matches if matches else [candidate])
        else:
            # Keep an explicitly named target even when the path does not
            # exist (grep merely errors on it). Dropping it left `targets`
            # empty, and the repo-wide fallback then judged `cwd` instead —
            # blocking explicit OUT-of-repo searches (2026-09-29 field
            # false-positive on a not-yet-created ledger directory).
            targets.append(candidate)
    return command_name, targets, recursive, search_root


def concrete_targets(scope, cwd: str):
    """Resolved search locations. An explicit target wins over the cwd."""
    _command_name, targets, _recursive, search_root = scope
    if targets:
        return targets
    if search_root:
        return [search_root]
    return [cwd]


def is_repo_wide(scope, cwd: str, work_repo: str) -> bool:
    """True only for a search whose concrete scope is the whole repo root."""
    return any(
        not _exempt_search_root(target) and os.path.realpath(target) == work_repo
        for target in concrete_targets(scope, cwd)
    )


def is_in_repo(scope, cwd: str, work_repo: str) -> bool:
    """True when any resolved target lies inside the guarded repository."""
    return any(
        not _exempt_search_root(target) and repo_root(target) == work_repo
        for target in concrete_targets(scope, cwd)
    )


def classify_directory_change(segment: str):
    """Return ('ok', path), ('unresolved', None), or None when not cd/pushd."""
    text = re.sub(r"^[\s({]+", "", segment.strip())
    text = PREFIX_RE.sub("", text)
    try:
        tokens = shlex.split(text)
    except ValueError:
        return None
    if not tokens:
        return None
    if os.path.basename(tokens[0]) == "builtin" and len(tokens) > 1:
        tokens = tokens[1:]
    name = os.path.basename(tokens[0])
    if name not in {"cd", "pushd"}:
        return None
    args = [token for token in tokens[1:] if token != "--"]
    if not args:
        return ("ok", os.path.expanduser("~"))
    if len(args) != 1 or _unresolved_token(args[0]):
        return ("unresolved", None)
    return ("ok", _expand_token(args[0]))


def guard_mode() -> str:
    """Resolve LOCTREE_FIRST_GUARD to 'off', 'strict', or 'advisory'."""
    value = os.environ.get("LOCTREE_FIRST_GUARD", "advisory").strip().lower()
    if value in ("0", "off", "false", "disabled"):
        return "off"
    if value in ("strict", "block", "enforce"):
        return "strict"
    return "advisory"


STRICT_MESSAGE = (
    "LOCTREE FIRST — name the QUESTION, not the pattern. grep/rg on the "
    "working repo is blocked (ZERO FALLBACK: 'command grep'/'command rg' do "
    "not bypass). Route the question:\n"
    "  shape of a module         loct focus DIR      "
    "(files, internal edges, external deps)\n"
    "  a file and its orbit      loct slice FILE     "
    "(deps + consumers — before any edit)\n"
    "  what breaks if I touch    loct impact FILE    "
    "(direct + transitive blast radius)\n"
    "  repo-wide signals         loct follow SCOPE   "
    "(dead, cycles, twins, hotspots, trace)\n"
    "  only then, text truth     loct find NAME      "
    "(exact boundary; multi-OR: A B; --where-symbol definition; "
    "--who-imports importers; grep -l: --paths-only)\n"
    "                            loct find --regex 'PAT'  "
    "(full metachars, (?i); raw text incl. markdown/comments/configs; "
    "-c/--count-only counts occurrences; --paths-only lists unique files; "
    "--json · --limit/--offset · --all)\n"
    "Most greps vanish once the question is named; what remains is literal "
    "text, and --regex covers it with a coverage line (scanned X of Y) — "
    "absence is trustworthy, unlike grep silence.\n"
    "Caveats: scan universe = indexed snapshot — 'loct scan' after creating "
    "files. Regex --file scoping is supported: use "
    "loct find PAT --file FILE --regex and check the file scope: receipt "
    "(requested/resolved/matched; resolved=true, indexed=true). Unresolved "
    "or ambiguous scope is not evidence of absence.\n"
    "INSTEAD OF PIPES: grep -c -> -c/--count-only (occurrences, not lines); "
    "grep -l -> --paths-only; sed -n 'A,Bp' F -> loct body F:A-B; "
    "grep PAT F -> loct find PAT --file F (add --regex for patterns). "
    "body FILE:START-END refuses paths outside the snapshot boundary.\n"
    "If loct genuinely cannot express the query, do NOT fall back to grep — "
    "report the gap at https://github.com/Loctree/loctree/issues with "
    "loct --version, OS, exact command, minimal reproducer, expected/actual "
    "output and snapshot scope/coverage (remove secrets). Pipe filters "
    "(cmd | grep), file listing (rg --files), and "
    "searches outside the working repo remain allowed.\n"
)

ADVISORY = (
    "LOCTREE RECIPE (advisory - the search ran untouched): a repo-wide text "
    "sweep often stands in for a structural question loct answers precisely: "
    "symbols: loct find NAME (multi-OR: A B; --where-symbol definition; "
    "--who-imports importers) | raw text/regex: loct find --regex 'PAT' "
    "(full metachars, (?i); --file FILE is supported: check file scope: "
    "resolved=true, indexed=true and coverage before interpreting absence; "
    "-c/--count-only counts occurrences; --paths-only lists unique files) | "
    "file + orbit before an edit: loct slice FILE | blast radius: "
    "loct impact FILE | module shape: loct focus DIR. When loct cannot "
    "express a query this search answered, report it at "
    "https://github.com/Loctree/loctree/issues with loct --version, OS, "
    "exact command, minimal reproducer, expected/actual output and snapshot "
    "scope/coverage (remove secrets)."
)


def emit_advisory() -> None:
    """Attach the recipe as context without touching the command or its result.

    stdout carries the Claude Code PreToolUse JSON contract
    (hookSpecificOutput.additionalContext reaches the model on exit 0);
    stderr carries the same text for harnesses that surface it. Unknown JSON
    fields are ignored by other harnesses, so both channels are safe no-ops
    where unsupported.
    """
    try:
        sys.stdout.write(
            json.dumps(
                {
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "additionalContext": ADVISORY,
                    }
                }
            )
            + "\n"
        )
    except Exception:
        pass
    sys.stderr.write(ADVISORY + "\n")


def main() -> int:
    """Advisory (default): always 0, attach a recipe on a repo-wide sweep.
    Strict (our machines): exit 2 with the recipe map for any in-repo search.

    Advisory keeps ``command``-prefixed fallbacks, pipe filters, file/subdir
    targets, and out-of-repo searches silent; strict denies every in-repo
    content search including the ``command`` spelling. File listing
    (rg --files), pipes, stdin filters, out-of-repo searches, and every parse
    failure pass in both modes (fail-open by design). Advisory never blocks
    and never mutates output.
    """
    mode = guard_mode()
    if mode == "off":
        return 0

    try:
        payload = json.load(sys.stdin)
        command = (payload.get("tool_input") or {}).get("command", "")
        cwd = payload.get("cwd") or os.getcwd()
    except Exception:
        return 0

    if not command:
        return 0
    work_repo = repo_root(cwd)
    if work_repo is None:
        return 0

    effective = cwd
    cwd_uncertain = False
    for segment in split_command_segments(command):
        change = classify_directory_change(segment)
        if change is not None:
            kind, target = change
            if kind != "ok" or not target:
                cwd_uncertain = True
                effective = None
            else:
                base = effective or cwd
                if not os.path.isabs(target):
                    target = os.path.join(base, target)
                effective = os.path.abspath(target)
                cwd_uncertain = False
            continue
        head = pipeline_head(segment)
        head = re.sub(r"^[\s({]+", "", head)
        head = PREFIX_RE.sub("", head)
        if DELIBERATE_FALLBACK_RE.match(head):
            if mode == "advisory":
                continue
            # Strict is zero-fallback: the `command` spelling routes the same.
            head = re.sub(r"^command\s+", "", head)
        if not GREP_RE.match(head):
            continue
        scope_cwd = effective if effective is not None else cwd
        scope = grep_scope(
            head,
            scope_cwd,
            relative_base_known=not cwd_uncertain and effective is not None,
        )
        if scope is None:
            continue
        judge_cwd = scope[3] or scope_cwd
        if mode == "strict":
            if is_in_repo(scope, judge_cwd, work_repo):
                sys.stderr.write(STRICT_MESSAGE)
                return 2
        elif is_repo_wide(scope, judge_cwd, work_repo):
            emit_advisory()
            return 0
    return 0


def self_test() -> int:
    """Assert the target-scope table. Exit 0 only when every row holds."""
    import subprocess
    import tempfile

    script = os.path.realpath(__file__)
    host = os.path.expanduser("~/Library/Caches")
    if not os.path.isdir(host) or _exempt_search_root(host):
        host = os.path.expanduser("~")
    tmp = tempfile.mkdtemp(prefix="loct-guard-", dir=host)
    failures = 0
    try:
        repo = os.path.join(tmp, "repo")
        sibling = os.path.join(tmp, "sibling")
        os.makedirs(os.path.join(repo, "src"))
        os.makedirs(os.path.join(repo, ".git"))
        os.makedirs(os.path.join(sibling, ".git"))
        outside = os.path.join(tmp, "outside.txt")
        open(outside, "w").close()
        inside = os.path.join(repo, "src", "lib.rs")
        open(inside, "w").close()
        cases = [
            ("rg needle .", "strict", 2, True),
            ("rg needle .", "advisory", 0, True),
            ("command rg needle .", "strict", 2, True),
            ("cd /tmp && rg needle", "strict", 0, False),
            ("grep needle /tmp/f", "strict", 0, False),
            (f"grep needle {outside}", "strict", 0, False),
            ("rg needle ~/.cargo", "strict", 0, False),
            ("rg needle ~/internal-artifacts", "strict", 0, False),
            ("cd ../sibling && rg needle", "strict", 0, False),
            ("cd $NO_SUCH_LOCT_DIR && rg needle", "strict", 0, False),
            ("rg needle $(pwd)", "strict", 0, False),
            ("rg --dir /tmp needle", "strict", 0, False),
            ("rg -C /tmp needle", "strict", 0, False),
            ("cd src && rg needle .", "strict", 2, True),
            (f"cd /tmp && rg needle {inside}", "strict", 2, True),
            ("rg --files", "strict", 0, False),
            ("cd /tmp && rg needle", "advisory", 0, False),
        ]
        print(f"{'command':<52} {'mode':<10} {'exp':>4} {'got':>4} result")
        for command, mode, expected, wants_message in cases:
            env = os.environ.copy()
            env["LOCTREE_FIRST_GUARD"] = mode
            env.pop("NO_SUCH_LOCT_DIR", None)
            payload = json.dumps({"cwd": repo, "tool_input": {"command": command}})
            result = subprocess.run(
                [sys.executable, script],
                input=payload,
                text=True,
                capture_output=True,
                env=env,
                cwd=repo,
            )
            message_ok = True
            if wants_message:
                message_ok = "loct --version" in result.stderr and "reproducer" in result.stderr
            elif mode == "strict":
                message_ok = "LOCTREE FIRST" not in result.stderr
            ok = result.returncode == expected and message_ok
            if not ok:
                failures += 1
            label = "ok" if ok else "FAIL"
            shown = command if len(command) <= 52 else command[:49] + "..."
            print(
                f"{shown:<52} {mode:<10} {expected:4} {result.returncode:4} {label}"
            )
            if not ok:
                print(result.stderr[-400:])
    finally:
        import shutil

        shutil.rmtree(tmp, ignore_errors=True)
    if failures:
        print(f"self-test: {failures} failed")
        return 1
    print("self-test: pass")
    return 0


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--self-test":
        sys.exit(self_test())
    sys.exit(main())
