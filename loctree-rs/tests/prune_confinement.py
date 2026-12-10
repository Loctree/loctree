#!/usr/bin/env python3
"""Actual-CLI prune regressions. Run: python3 loctree-rs/tests/prune_confinement.py /path/to/loct.

Every destructive operation is confined to this process's private temporary tree.
Symlink and POSIX permission controls are skipped on unsupported platforms.
"""
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

LOCT = str(Path(sys.argv.pop(1)).resolve())


def inventory(root):
    """Hash regular bytes and link text, never follow directory links."""
    rows = []
    for base, dirs, files in os.walk(root, followlinks=False):
        for name in sorted(dirs + files):
            path = Path(base) / name
            meta = path.lstat()
            kind = stat.S_IFMT(meta.st_mode)
            body = os.readlink(path) if path.is_symlink() else (
                hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else ''
            )
            rows.append((str(path.relative_to(root)), kind, body, meta.st_mtime_ns))
    return sorted(rows)


class PruneConfinement(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='loct-prune-owned-')
        self.addCleanup(self.tmp.cleanup)
        self.base = Path(self.tmp.name)
        self.root = self.base / 'root'
        self.root.mkdir()
        (self.root / 'source-sentinel').write_text('source')
        self.outside = self.base / 'outside'
        self.outside.mkdir()
        (self.outside / 'non-cache-sentinel').write_text('foreign')

    def snapshot(self, cache, name, age=0, body='{}'):
        path = cache / name
        path.mkdir(parents=True)
        snapshot = path / 'snapshot.json'
        snapshot.write_text(body)
        os.utime(snapshot, (1_700_000_000 + age, 1_700_000_000 + age))
        return path

    def run_prune(self, *args, root=None, success=True):
        result = subprocess.run(
            [LOCT, 'prune-old-artifacts', '--root', str(root or self.root), *args],
            text=True, capture_output=True, timeout=10,
        )
        if success:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn('[error]', result.stderr)
        return result

    def link(self, source, target):
        if os.name != 'posix':
            self.skipTest('POSIX symlink control')
        target.symlink_to(source, target_is_directory=source.is_dir())

    def test_regular_nested_dry_run_keep_and_zero(self):
        for parent in [self.root, self.root / 'nested' / 'project']:
            cache = parent / '.loctree'
            self.snapshot(cache, 'old@abc', 0)
            self.snapshot(cache, 'new@def', 1)
            (cache / 'flat-sentinel').write_text('do not delete')
            (cache / 'snapshot.json').write_text('flat legacy snapshot')
            (cache / 'ordinary').mkdir()
            (cache / 'ordinary' / 'sentinel').write_text('not a snapshot')
        before = inventory(self.base)
        result = self.run_prune('--include-sub', '--keep', '1')
        self.assertEqual(inventory(self.base), before)
        self.assertIn('would remove 2 snapshot dir(s)', result.stdout)
        self.run_prune('--include-sub', '--keep', '1', '--apply')
        for parent in [self.root, self.root / 'nested' / 'project']:
            self.assertFalse((parent / '.loctree' / 'old@abc').exists())
            self.assertTrue((parent / '.loctree' / 'new@def').is_dir())
        self.run_prune('--include-sub', '--keep', '0', '--apply')
        for parent in [self.root, self.root / 'nested' / 'project']:
            cache = parent / '.loctree'
            self.assertFalse((cache / 'new@def').exists())
            self.assertEqual((cache / 'flat-sentinel').read_text(), 'do not delete')
            self.assertEqual((cache / 'snapshot.json').read_text(), 'flat legacy snapshot')
            self.assertTrue((cache / 'ordinary' / 'sentinel').is_file())
        self.assertEqual((self.root / 'source-sentinel').read_text(), 'source')

    def test_language_child_link_cannot_delete_sibling(self):
        for language, filename, body in [
            ('rust', 'lib.rs', 'pub fn sentinel() {}'),
            ('python', 'main.py', 'print("sentinel")'),
            ('typescript', 'main.ts', 'export const sentinel = 1;'),
        ]:
            with self.subTest(language=language):
                root = self.root / language
                root.mkdir()
                (root / filename).write_text(body)
                outside = self.outside / language
                old = self.snapshot(outside / '.loctree', 'old@aaaaaaaa')
                self.snapshot(outside / '.loctree', 'new@bbbbbbbb', 1)
                self.link(outside, root / 'outside-link')
                before = inventory(outside)
                preview = self.run_prune('--include-sub', '--keep', '1', root=root)
                self.assertEqual(inventory(outside), before)
                self.run_prune('--include-sub', '--keep', '1', '--apply', root=root)
                self.assertTrue(old.is_dir(), preview.stdout)
                self.assertNotIn('would-drop', preview.stdout)
                self.assertEqual(inventory(outside), before)
                self.assertEqual((root / filename).read_text(), body)
                print(json.dumps(dict(language=language, preview_exit=preview.returncode,
                    outside_before_sha256=hashlib.sha256(repr(before).encode()).hexdigest(),
                    outside_after_sha256=hashlib.sha256(repr(inventory(outside)).encode()).hexdigest(),
                    external_old_survives=old.is_dir(), source_preserved=True)))

    def test_root_cache_link_is_skipped(self):
        self.snapshot(self.outside / '.loctree', 'old@abc')
        self.link(self.outside / '.loctree', self.root / '.loctree')
        before = inventory(self.outside)
        self.run_prune('--keep', '0', '--apply')
        self.assertEqual(inventory(self.outside), before)
        self.assertTrue((self.root / '.loctree').is_symlink())

    def test_snapshot_directory_and_marker_links_are_skipped(self):
        cache = self.root / '.loctree'
        cache.mkdir()
        old = self.snapshot(self.outside, 'old@abc')
        self.link(old, cache / 'linked@abc')
        marker = cache / 'marker@def'
        marker.mkdir()
        self.link(old / 'snapshot.json', marker / 'snapshot.json')
        before = inventory(self.base)
        self.run_prune('--keep', '0', '--apply')
        self.assertEqual(inventory(self.base), before)

    def test_size_walk_and_project_walk_loops_terminate(self):
        self.link(self.root, self.root / 'loop')
        victim = self.snapshot(self.root / '.loctree', 'old@abc')
        self.link(victim, victim / 'loop')
        self.link(self.outside, victim / 'foreign-size')
        before = inventory(self.outside)
        self.run_prune('--include-sub', '--keep', '0')
        self.assertTrue(victim.exists())
        self.run_prune('--include-sub', '--keep', '0', '--apply')
        self.assertFalse(victim.exists())
        self.assertEqual(inventory(self.outside), before)

    def test_nested_intermediate_link_is_skipped(self):
        nested = self.root / 'regular' / 'deeper'
        nested.mkdir(parents=True)
        self.snapshot(self.outside / '.loctree', 'old@abc')
        self.link(self.outside, nested / 'outside-link')
        before = inventory(self.base)
        self.run_prune('--include-sub', '--keep', '0', '--apply')
        self.assertEqual(inventory(self.base), before)

    def test_internal_child_links_are_also_skipped(self):
        victim = self.snapshot(self.root / 'regular' / '.loctree', 'old@abc')
        self.link(self.root / 'regular', self.root / 'alias')
        result = self.run_prune('--include-sub', '--keep', '0', '--apply')
        self.assertFalse(victim.exists())
        self.assertIn('removed 1 snapshot dir(s)', result.stdout)

    def test_explicit_root_alias_and_skip_dirs(self):
        self.snapshot(self.root / '.loctree', 'old@abc')
        for name in ['.git', 'target', 'node_modules', '.venv', 'dist', 'build']:
            self.snapshot(self.root / name / '.loctree', 'skip@abc')
        alias = self.base / 'alias'
        self.link(self.root, alias)
        self.run_prune('--include-sub', '--keep', '0', '--apply', root=alias)
        self.assertFalse((self.root / '.loctree' / 'old@abc').exists())
        for name in ['.git', 'target', 'node_modules', '.venv', 'dist', 'build']:
            self.assertTrue((self.root / name / '.loctree' / 'skip@abc').is_dir())

    def test_unrelated_marker_and_latest_are_not_branch_snapshots(self):
        cache = self.root / '.loctree'
        notes = self.snapshot(cache, 'personal-notes', body='{"notes": true}')
        latest = self.snapshot(cache, 'latest', body='{"metadata":{"git_scan_id":"main@abc"}}')
        legacy = self.snapshot(cache, 'legacy_branch', body='{"metadata":{"git_scan_id":"legacy_branch"}}')
        self.snapshot(cache, 'branch@a1')
        self.run_prune('--keep', '0', '--apply')
        self.assertTrue(notes.exists())
        self.assertTrue(latest.exists())
        self.assertFalse(legacy.exists())
        self.assertFalse((cache / 'branch@a1').exists())

    @unittest.skipUnless(os.name == 'posix' and os.geteuid() != 0, 'requires unprivileged POSIX permissions')
    def test_unreadable_inventory_fails(self):
        cache = self.root / '.loctree'
        victim = self.snapshot(cache, 'old@abc')
        self.addCleanup(os.chmod, cache, 0o700)
        cache.chmod(0)
        self.run_prune('--keep', '0', '--apply', success=False)
        cache.chmod(0o700)
        self.assertTrue(victim.exists())

    @unittest.skipUnless(os.name == 'posix' and os.geteuid() != 0, 'requires unprivileged POSIX permissions')
    def test_delete_failure_returns_nonzero(self):
        cache = self.root / '.loctree'
        victim = self.snapshot(cache, 'old@abc')
        self.addCleanup(os.chmod, cache, 0o700)
        cache.chmod(0o500)
        result = self.run_prune('--keep', '0', '--apply', success=False)
        cache.chmod(0o700)
        self.assertTrue(victim.exists())
        self.assertIn('removed 0 snapshot dir(s)', result.stdout)

    @unittest.skipUnless(os.name == 'posix' and os.geteuid() != 0, 'requires unprivileged POSIX permissions')
    def test_size_failure_aborts_complete_plan_before_deleting(self):
        first = self.snapshot(self.root / '.loctree', 'first@abc')
        second = self.snapshot(self.root / '.loctree', 'second@def')
        blocked = second / 'unreadable'
        blocked.mkdir()
        self.addCleanup(os.chmod, blocked, 0o700)
        blocked.chmod(0)
        self.run_prune('--keep', '0', '--apply', success=False)
        blocked.chmod(0o700)
        self.assertTrue(first.is_dir())
        self.assertTrue(second.is_dir())

    @unittest.skipUnless(os.name == 'posix' and os.geteuid() != 0, 'requires unprivileged POSIX permissions')
    def test_partial_delete_failure_is_not_success(self):
        first = self.snapshot(self.root / '.loctree', 'first@abc')
        cache = self.root / 'nested' / '.loctree'
        second = self.snapshot(cache, 'second@def')
        self.addCleanup(os.chmod, cache, 0o700)
        cache.chmod(0o500)
        result = self.run_prune('--include-sub', '--keep', '0', '--apply', success=False)
        cache.chmod(0o700)
        self.assertFalse(first.exists())
        self.assertTrue(second.is_dir())
        self.assertIn('removed 1 snapshot dir(s)', result.stdout)
        self.assertIn('incomplete', result.stderr)


if __name__ == '__main__':
    unittest.main(verbosity=2)
