#!/usr/bin/env python3
"""Map first, then let engineers work. One reminder per session/repository.

Advisory is the shipped default. Strict pauses only the first broad search;
completed CLI/MCP structural queries clear the reminder. Files, listing, stdin,
pipes and outside-repo searches pass. Parsing uncertainty and absent session
identity fail open. Supports Claude Bash, Codex native and literal code mode.
"""
import ast
import glob
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import time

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


GUIDE = """LOCTREE FIRST — przed szerokim przeszukiwaniem repo poznaj strukturę.
Orientacja: loct repo-view / context. Moduł: focus. Plik i otoczenie: slice.
Skutki zmiany: impact. Symbole: find / occurrences / body. Sygnały: follow.
To jednorazowe przypomnienie dla tej sesji i repo, nie zakaz pracy.
Po mapowaniu używaj rg/grep do literalnego detalu. Wskazane pliki,
rg --files, filtry potoków i dane poza repo przechodzą od razu.
Gdy Loctree nie odpowiada na pytanie, użyj lokalnego narzędzia i opisz lukę
w private contributor feedback (not exported).
"""

ADVISORY = (
    "LOCTREE RECIPE (advisory — command unchanged): map structural questions "
    "with loct repo-view / context / focus; inspect loct slice FILE before "
    "editing and loct impact FILE before refactoring. Use loct find NAME or "
    "loct find --regex 'PAT' for symbols and raw text. This reminder appears "
    "once per session/repo. Literal file reads, rg --files and pipe filters "
    "are ordinary work. If Loctree cannot answer, continue with the useful "
    "tool and append the gap to private contributor feedback (not exported)."
)


def guard_mode():
    value = os.environ.get("LOCTREE_FIRST_GUARD", "advisory").strip().lower()
    if value in ("0", "off", "false", "disabled"):
        return "off"
    if value in ("strict", "block", "enforce"):
        return "strict"
    return "advisory"


def emit_advisory():
    print(json.dumps({"hookSpecificOutput": {
        "hookEventName": "PreToolUse", "additionalContext": ADVISORY,
    }}))
    print(ADVISORY, file=sys.stderr)


def root(path):
    p = Path(path).expanduser().resolve()
    if not p.is_dir():
        p = p.parent
    for d in (p, *p.parents):
        if (d / ".git").exists():
            return d


def decode(s):
    try:
        return json.loads(s) if s.startswith('"') else ast.literal_eval(s)
    except (ValueError, SyntaxError):
        return None


LITERAL = r"""("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')"""


def strip_redirections(command):
    """Remove shell redirects, preserving quoted patterns and arguments."""
    target = r"(?:" + LITERAL + r"|(?:\\.|[^\s;&|()<>])+)"
    # Quoted spans win before the redirect alternative. Thus a regex such as
    # 'value>limit' remains a pattern, while 2>/dev/null is never a search path.
    expression = LITERAL + r"|(?:\d*(?:&>>?|>&|<&|<>|>\||>>?|<)\s*" + target + r")"
    def replacement(match):
        if match.group(1):
            return match.group(0)
        # Preserve the scope of a redirected stdin filter while dropping its
        # filename: plain rg reads stdin rather than recursively walking cwd.
        return " - " if re.match(r"\d*<", match.group(0)) else " "

    return re.sub(expression, replacement, command)


def commands(payload):
    inp = payload.get("tool_input", {})
    cwd = payload.get("cwd") or payload.get("session_cwd") or os.getcwd()
    if isinstance(inp, dict):
        cwd = inp.get("workdir") or inp.get("cwd") or cwd
        cmd = inp.get("cmd") or inp.get("command")
        if isinstance(cmd, list):
            cmd = shlex.join(cmd)
        if isinstance(cmd, str):
            yield cmd, cwd
        code = inp.get("code") or inp.get("source") or ""
    else:
        code = inp if isinstance(inp, str) else ""
    # Literal object calls only. Dynamic JS is deliberately not evaluated.
    for m in re.finditer(
        r"exec_command\s*\(\s*\{((?:[^{}]|\{[^{}]*\})*)\}", code, re.S
    ):
        obj = m.group(1)
        cmd = re.search(r"\bcmd\s*:\s*" + LITERAL, obj)
        wd = re.search(r"\bworkdir\s*:\s*" + LITERAL, obj)
        if cmd and (value := decode(cmd.group(1))) is not None:
            yield value, (decode(wd.group(1)) if wd else cwd) or cwd


def segments(command):
    lexer = shlex.shlex(command, posix=True, punctuation_chars=";&|()")
    lexer.whitespace += "\n"
    lexer.whitespace_split = True
    lexer.commenters = "#"
    tokens = list(lexer)
    part, piped = [], False
    for token in tokens + [";"]:
        if token in (";", "&&", "||", "|", "&", "(", ")"):
            if part:
                yield part, piped
            part = []
            piped = token == "|"
        else:
            part.append(token)


def search_repos(command, cwd, whole_repo=False):
    # Preserve newline command boundaries outside quotes through shlex lexer.
    rebuilt = ";".join(strip_redirections(part) for part in split_command_segments(command))
    for args, piped in segments(rebuilt):
        if whole_repo and args and args[0] == "command":
            continue
        while args and (
            args[0] in ("command", "sudo", "env") or re.match(r"^\w+=", args[0])
        ):
            args = args[1:]
        if not args:
            continue
        name = Path(args[0]).name
        if name == "cd" and len(args) == 2:
            cwd = str((Path(cwd) / os.path.expanduser(args[1])).resolve())
            continue
        if name in ("sh", "bash", "zsh"):
            for i, a in enumerate(args[1:], 1):
                if a in ("-c", "-lc", "-ic") and len(args) > i + 1:
                    yield from search_repos(args[i + 1], cwd, whole_repo)
            continue
        if piped or name not in ("rg", "grep", "egrep", "fgrep"):
            continue
        if name == "rg" and "--files" in args:
            continue
        paths, pattern, unknown, i = [], False, False, 1
        value_opts = {
            "-g",
            "--glob",
            "--iglob",
            "-t",
            "--type",
            "-T",
            "--type-not",
            "-A",
            "-B",
            "-C",
            "--context",
            "--after-context",
            "--before-context",
            "-m",
            "--max-count",
            "--max-depth",
            "--exclude",
            "--include",
            "--exclude-dir",
            "-d",
            "--directories",
            "-D",
            "--devices",
        }
        while i < len(args):
            t = args[i]
            if t == "--":
                i += 1
                break
            if t == "-":
                unknown = True
                i += 1
                continue
            if t in ("-e", "--regexp", "-f", "--file"):
                pattern = True
                i += 2
                continue
            if t in value_opts:
                i += 2
                continue
            if t.startswith("-"):
                if t.split("=", 1)[0] in ("--regexp", "--file"):
                    pattern = True
                i += 1
                continue
            if not pattern:
                pattern = True
            elif "$" in t or "`" in t:
                unknown = True
            else:
                path = Path(cwd) / os.path.expanduser(t)
                matches = glob.glob(str(path)) if glob.has_magic(str(path)) else []
                if matches:
                    paths.extend(Path(match) for match in matches)
                else:
                    paths.append(path)
            i += 1
        # Following --, every argument is literal (including dash-prefixed paths).
        for t in args[i:]:
            if not pattern:
                pattern = True
            elif t != "-":
                paths.append(Path(cwd) / os.path.expanduser(t))
        if paths:
            repo = root(cwd)
            if repo and any(
                p.resolve() == repo if whole_repo else root(p) == repo and p.is_dir()
                for p in paths
            ):
                yield repo
        elif (
            not unknown
            and root(cwd)
            and (
                name == "rg"
                or any(a.startswith("-") and ("r" in a or "R" in a) for a in args[1:])
            )
        ):
            repo = root(cwd)
            if not whole_repo or Path(cwd).resolve() == repo:
                yield repo


def searches_repo(command, cwd):
    return bool(list(search_repos(command, cwd)))


STRUCTURAL_COMMANDS = frozenset({
    "context", "repo-view", "repo_view", "focus", "slice", "impact", "find",
    "occurrences", "body", "follow", "tree", "hotspots", "crowd", "tagmap",
    "calls", "reach", "coverage",
})


def state_path(payload, repo):
    """Store flags only, scoped to an actual harness session id and repo."""
    session = payload.get("session_id") or payload.get("thread_id") or os.environ.get("CODEX_THREAD_ID")
    if not session or repo is None:
        return None
    key = hashlib.sha256((str(repo) + "\0" + str(session)).encode()).hexdigest()
    return Path(repo) / ".loctree" / "hook-state" / (key + ".json")


def read_state(path):
    if path is None:
        return {}
    try:
        state = json.loads(path.read_text())
        return state if isinstance(state, dict) else {}
    except (OSError, ValueError):
        return {}


def write_state(path, state):
    if path is None:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=".receipt-", dir=path.parent)
    try:
        with os.fdopen(fd, "w") as output:
            json.dump(state, output)
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def structural_repos(payload):
    """Identify completed CLI/MCP structural requests without evaluating code."""
    for command, cwd in commands(payload):
        for args, piped in segments(";".join(split_command_segments(command))):
            if args and Path(args[0]).name == "cd" and len(args) == 2:
                cwd = str((Path(cwd) / os.path.expanduser(args[1])).resolve())
            if args and not piped and Path(args[0]).name in ("loct", "loctree"):
                if len(args) > 1 and args[1] in STRUCTURAL_COMMANDS and (repo := root(cwd)):
                    yield repo
    inp = payload.get("tool_input", {})
    if isinstance(inp, dict):
        project = inp.get("project")
        tool = payload.get("tool_name", "")
        if "loctree" in tool and tool.rsplit("__", 1)[-1] in STRUCTURAL_COMMANDS:
            if isinstance(project, str) and Path(project).is_absolute() and (repo := root(project)):
                yield repo
        code = inp.get("code") or inp.get("source") or ""
    else:
        code = inp if isinstance(inp, str) else ""
    for match in re.finditer(r"loctree_mcp__(\w+)\s*\(\s*\{([^{}]*)\}", code, re.S):
        project = re.search(r"\bproject\s*:\s*" + LITERAL, match.group(2))
        if match.group(1) in STRUCTURAL_COMMANDS and project:
            value = decode(project.group(1))
            if isinstance(value, str) and Path(value).is_absolute() and (repo := root(value)):
                yield repo


def record_structure(payload):
    response = payload.get("tool_response") or payload.get("tool_result") or {}
    if isinstance(response, dict) and (response.get("isError") or response.get("exit_code", 0) != 0):
        return
    for repo in set(structural_repos(payload)):
        path = state_path(payload, repo)
        state = read_state(path)
        state["mapped"] = True
        write_state(path, state)


CONTEXT_TIMEOUT = 4
SOURCE_MANIFESTS = ("Cargo.toml", "pyproject.toml", "package.json", "go.mod", "Package.swift", "CMakeLists.txt")
DATA_ROOT_NAMES = frozenset({"internal-artifacts", ".codescribe", ".codex", ".claude", ".aicx", ".ai-memories"})


def context_command(args, repo, deadline):
    """One bounded process group, including wrapper descendants and inherited pipes."""
    remaining = deadline - time.monotonic()
    if remaining <= 0 or os.name != "posix":
        return None
    try:
        process = subprocess.Popen(args, cwd=repo, text=True, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=True)
    except OSError:
        return None
    try:
        stdout, stderr = process.communicate(timeout=remaining)
        return subprocess.CompletedProcess(args, process.returncode, stdout, stderr)
    except subprocess.TimeoutExpired:
        return None
    finally:
        # The group may still contain children even after its leader has exited.
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.communicate()


def context_source_repo(path, deadline):
    repo = root(path)
    data_roots = {(Path.home() / name).resolve() for name in DATA_ROOT_NAMES}
    data_roots.update(Path(os.environ[name]).expanduser().resolve()
                      for name in ("VIBECRAFTED_HOME", "CODEX_HOME") if os.environ.get(name))
    if repo is None or repo in data_roots:
        return None
    if not any((repo / manifest).is_file() for manifest in SOURCE_MANIFESTS):
        return None
    relative = path.relative_to(repo)
    if any(part in {".git", ".loctree", "node_modules", "target", "dist", "build"}
           for part in relative.parts):
        return None
    tracked = context_command(["git", "ls-files", "--error-unmatch", "--", str(relative)],
                              repo, deadline)
    return repo if tracked is not None and tracked.returncode == 0 else None


def file_context(payload):
    inp = payload.get("tool_input") or {}
    name = payload.get("tool_name", "")
    event = payload.get("hook_event_name", "PostToolUse")
    cwd = payload.get("cwd") or payload.get("session_cwd") or os.getcwd()
    if isinstance(inp, dict):
        cwd = inp.get("workdir") or inp.get("cwd") or cwd
    paths = []
    editing = any(s in name.lower() for s in ("edit", "write", "patch"))
    if isinstance(inp, dict):
        if inp.get("file_path"):
            paths.append(inp["file_path"])
        patch = inp.get("patch") or inp.get("input") or ""
    else:
        patch = inp if isinstance(inp, str) else ""
    if editing:
        paths += re.findall(r"^\*\*\* (?:Update|Add|Delete) File: (.+)$", patch, re.M)
    elif name.lower().endswith("read"):
        pass
    else:
        for cmd, wd in commands(payload):
            try:
                for args, _ in segments(cmd):
                    if args and Path(args[0]).name == "cat":
                        paths += [
                            str(Path(wd) / p) for p in args[1:] if not p.startswith("-")
                        ]
            except ValueError:
                pass
    output = []
    deadline = time.monotonic() + CONTEXT_TIMEOUT
    for target in list(dict.fromkeys(paths))[:3]:
        p = (Path(cwd) / target).resolve()
        repo = context_source_repo(p, deadline)
        if repo is None or not p.is_file():
            continue
        # Slice's legacy path ignores --no-scan; context materializes an atlas.
        # Focus/impact use the shared non-acquiring snapshot authority instead.
        action = "impact" if editing else "focus"
        target = p.relative_to(repo) if editing else p.parent.relative_to(repo)
        r = context_command(["loct", action, str(target), "--no-scan",
                             "--fail-stale", "--quiet"], repo, deadline)
        if r is not None and r.returncode == 0 and "no snapshot found" not in r.stderr:
            output.append(r.stdout[:10000])
    if output:
        print(
            json.dumps(
                {
                    "hookSpecificOutput": {
                        "hookEventName": event,
                        "additionalContext": "LOCTREE — "
                        + ("impact after edit" if editing else "read context")
                        + "\n"
                        + "\n".join(output),
                    }
                }
            )
        )


def main():
    try:
        payload = json.load(sys.stdin)
        if "--context" in sys.argv or "--record" in sys.argv:
            record_structure(payload)
            if "--context" in sys.argv:
                file_context(payload)
        else:
            mode = guard_mode()
            if mode == "off":
                return 0
            for cmd, cwd in commands(payload):
                for repo in search_repos(cmd, cwd, whole_repo=mode == "advisory"):
                    path = state_path(payload, repo)
                    state = read_state(path)
                    if state.get("mapped") or state.get("reminded"):
                        continue
                    # An unidentified session cannot carry a truthful receipt.
                    # Give advice rather than blocking it on every command.
                    if path is None:
                        emit_advisory()
                        continue
                    state["reminded"] = True
                    write_state(path, state)
                    if mode == "advisory":
                        emit_advisory()
                        continue
                    print(GUIDE, file=sys.stderr)
                    return 2
    except (ValueError, TypeError, OSError):
        return 0
    return 0


if __name__ == "__main__":
    sys.exit(main())
