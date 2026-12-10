"""Hooks resolve the repo root at the nearest repo boundary, never past it.

Regression: a nested git checkout (no snapshot of its own) under a plain folder that
holds a stray `.loctree/` made the Edit/Read hooks treat the outer folder as the repo,
run `loct` there and inject its refusal ("no git repository at ...") into every turn.
"""

from __future__ import annotations

import json
import os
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


def _stub_loct(bin_dir: Path, record: Path) -> None:
    # The hooks prepend well-known bin dirs to PATH, so HOME/.cargo/bin is the one slot
    # that wins over an installed loct; the stub records where it was asked to run.
    bin_dir.mkdir(parents=True)
    stub = bin_dir / "loct"
    stub.write_text(f'#!/usr/bin/env bash\nprintf "%s\\n" "$PWD" >> "{record}"\necho "stub loct $*"\n')
    stub.chmod(0o755)


def _tree(tmp_path: Path, inner_snapshot: bool) -> tuple[Path, Path]:
    outer = tmp_path / "workspace"
    (outer / ".loctree").mkdir(parents=True)  # stray snapshot dir in a non-repo folder
    inner = outer / "nested" / "app"
    (inner / ".git").mkdir(parents=True)
    if inner_snapshot:
        (inner / ".loctree").mkdir()
    src = inner / "src" / "service.py"
    src.parent.mkdir(parents=True)
    src.write_text("def run():\n    return 1\n")
    return inner, src


def _run(hook: str, payload: dict, home: Path) -> subprocess.CompletedProcess:
    env = {"HOME": str(home), "PATH": os.environ["PATH"], "LOCT_HOOK_LOG_FILE": str(home / "hook.log")}
    return subprocess.run(
        ["bash", str(HOOKS / hook)], input=json.dumps(payload), capture_output=True,
        text=True, env=env, timeout=60,
    )


@pytest.mark.parametrize("hook,tool", [("loct-edit-warning.sh", "Edit"), ("loct-read-context.sh", "Read")])
def test_nested_repo_without_snapshot_does_not_borrow_outer_folder(tmp_path, hook, tool):
    home, record = tmp_path / "home", tmp_path / "calls.txt"
    _stub_loct(home / ".cargo" / "bin", record)
    inner, src = _tree(tmp_path, inner_snapshot=False)
    out = _run(hook, {"tool_name": tool, "tool_input": {"file_path": str(src)}, "cwd": str(inner)}, home)
    assert out.returncode == 0, out.stderr
    assert not record.exists(), f"loct ran in {record.read_text()!r} for a repo with no snapshot"
    assert "workspace" not in out.stdout


@pytest.mark.parametrize("hook,tool", [("loct-edit-warning.sh", "Edit"), ("loct-read-context.sh", "Read")])
def test_nested_repo_with_snapshot_runs_in_that_repo(tmp_path, hook, tool):
    home, record = tmp_path / "home", tmp_path / "calls.txt"
    _stub_loct(home / ".cargo" / "bin", record)
    inner, src = _tree(tmp_path, inner_snapshot=True)
    out = _run(hook, {"tool_name": tool, "tool_input": {"file_path": str(src)}, "cwd": str(inner)}, home)
    assert out.returncode == 0, out.stderr
    assert record.exists(), "loct never ran for a repo with its own snapshot"
    assert set(record.read_text().split()) == {str(inner)}


def test_grep_augment_stays_inside_nested_repo(tmp_path):
    home, record = tmp_path / "home", tmp_path / "calls.txt"
    _stub_loct(home / ".cargo" / "bin", record)
    inner, _ = _tree(tmp_path, inner_snapshot=False)
    out = _run("loct-grep-augment.sh",
               {"tool_name": "Grep", "tool_input": {"pattern": "run", "path": str(inner)}, "cwd": str(inner)}, home)
    assert out.returncode == 0, out.stderr
    if record.exists():
        assert set(record.read_text().split()) == {str(inner)}, "grep augment ran loct outside the nested repo"
