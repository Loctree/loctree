"""Hooks resolve the repo root at the nearest repo boundary, never past it.

Regression: a nested git checkout (no snapshot of its own) under a plain folder that
holds a stray `.loctree/` made the Edit/Read hooks treat the outer folder as the repo,
run `loct` there and inject its refusal ("no git repository at ...") into every turn.
"""

from __future__ import annotations

import json
import os
import shlex
import shutil
import subprocess
from pathlib import Path

import pytest

PLUGIN_ROOT = Path(__file__).resolve().parents[1]
HOOKS = PLUGIN_ROOT / "hooks"

pytestmark = pytest.mark.skipif(
    shutil.which("jq") is None or shutil.which("bash") is None,
    reason="hooks need bash and jq",
)


def _stub_loct(bin_dir: Path, record: Path, reply: str = '{"exists":false}', status: int = 0) -> None:
    # The hooks prepend well-known bin dirs to PATH, so HOME/.cargo/bin is the one slot
    # that wins over an installed loct; the stub records where it was asked to run.
    bin_dir.mkdir(parents=True)
    stub = bin_dir / "loct"
    stub.write_text(f"""#!/usr/bin/env bash
printf '%s|%s\\n' "$PWD" "$*" >> {shlex.quote(str(record))}
if [[ "$1" == snapshot-path ]]; then
  echo diagnostic >&2
  printf '%s\\n' {shlex.quote(reply)}
  exit {status}
fi
echo "stub loct $*"
""")
    stub.chmod(0o755)


def _tree(tmp_path: Path, inner_snapshot: bool) -> tuple[Path, Path]:
    outer = tmp_path / "workspace"
    (outer / ".loctree").mkdir(parents=True)  # stray snapshot dir in a non-repo folder
    inner = outer / "nested" / "my app"
    (inner / ".git").mkdir(parents=True)
    if inner_snapshot:
        (inner / ".loctree").mkdir()
    src = inner / "src" / "service.py"
    src.parent.mkdir(parents=True)
    src.write_text("def run():\n    return 1\n")
    return inner, src


def _run(hook: str, payload: dict, home: Path) -> subprocess.CompletedProcess:
    env = {
        "HOME": str(home), "TMPDIR": str(home), "PATH": os.environ["PATH"],
        "LOCT_HOOK_LOG_FILE": str(home / "hook.log"),
    }
    return subprocess.run(
        ["bash", str(HOOKS / hook)], input=json.dumps(payload), capture_output=True,
        text=True, env=env, timeout=60,
    )


def _windows_input(home: Path, target: Path) -> str:
    # Exercise the Git Bash conversion boundary on Unix CI.
    native = "C:\\my app\\src" + ("\\service.py" if target.is_file() else "")
    shim = home / ".cargo" / "bin" / "cygpath"
    shim.write_text(f"""#!/usr/bin/env bash
[[ "$3" == {shlex.quote(native)} ]] || exit 1
printf '%s\\n' {shlex.quote(str(target))}
""")
    shim.chmod(0o755)
    return native


FILE_HOOKS = [("loct-edit-warning.sh", "Edit", "impact"), ("loct-read-context.sh", "Read", "slice")]


@pytest.mark.parametrize("hook,tool,query", FILE_HOOKS)
@pytest.mark.parametrize("reply,status", [
    ('{"exists":false,"artifacts":{"snapshot.db":{"exists":true}}}', 0),
    ('{"exists":"true"}', 0),
    ('invalid JSON', 0),
    ('{"exists":true}', 1),
])
def test_nested_repo_without_snapshot_does_not_borrow_outer_folder(tmp_path, hook, tool, query, reply, status):
    home, record = tmp_path / "home", tmp_path / "calls.txt"
    _stub_loct(home / ".cargo" / "bin", record, reply, status)
    inner, src = _tree(tmp_path, inner_snapshot=False)
    out = _run(hook, {"tool_name": tool, "tool_input": {"file_path": str(src)}, "cwd": str(inner)}, home)
    assert out.returncode == 0, out.stderr
    assert out.stdout == out.stderr == ""
    assert record.read_text().splitlines() == [f"{inner}|snapshot-path --json"]


@pytest.mark.parametrize("hook,tool,query", FILE_HOOKS)
@pytest.mark.parametrize("publication", ["marker", "sqlite", "worktree", "windows", "relative"])
def test_nested_repo_with_published_snapshot(tmp_path, hook, tool, query, publication):
    home, record = tmp_path / "home", tmp_path / "calls.txt"
    _stub_loct(home / ".cargo" / "bin", record, '{"exists":true,"snapshot_format":"sqlite"}')
    inner, src = _tree(tmp_path, inner_snapshot=publication == "marker")
    if publication == "worktree":
        (inner / ".git").rmdir()
        (inner / ".git").write_text("gitdir: ../actual.git\n")
    path = _windows_input(home, src) if publication == "windows" else str(src)
    if publication == "relative":
        path = str(src.relative_to(inner.parent))
    payload = {"tool_name": tool, "tool_input": {"file_path": path}, "cwd": str(inner.parent)}
    out = _run(hook, payload, home)
    assert out.returncode == 0, out.stderr
    assert out.stderr == ""
    expected = [] if publication == "marker" else [f"{inner}|snapshot-path --json"]
    assert record.read_text().splitlines() == [*expected, f"{inner}|{query} src/service.py"]
    context = json.loads(out.stdout)["hookSpecificOutput"]["additionalContext"]
    assert f"stub loct {query} src/service.py" in context


@pytest.mark.parametrize("hook", ["loct-grep-augment.sh", "../../ai-hooks/loct-grep-augment.sh"])
@pytest.mark.parametrize("path_kind", ["absolute", "relative", "windows"])
def test_grep_augment_stays_inside_nested_repo(tmp_path, hook, path_kind):
    home, record = tmp_path / "home", tmp_path / "calls.txt"
    _stub_loct(home / ".cargo" / "bin", record)
    inner, src = _tree(tmp_path, inner_snapshot=False)
    path = str(src.parent)
    if path_kind == "relative":
        path = str(src.parent.relative_to(inner.parent))
    elif path_kind == "windows":
        path = _windows_input(home, src.parent)
    out = _run(hook, {"tool_name": "Grep", "tool_input": {"pattern": "run", "path": path},
                      "cwd": str(inner.parent)}, home)
    assert out.returncode == 0, out.stderr
    assert record.read_text().splitlines() == [f"{inner}|find run"]
