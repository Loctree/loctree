#!/usr/bin/env python3
"""Exercise the native build scripts across linked worktrees in ONE supplied target.

Run separately from cargo test, while exclusively leasing CARGO_TARGET_DIR:
  python3 loctree-rs/tests/build_identity_cargo.py --out /owned/identity-control
No extra target, release stamp override, network, or product checkout edit is used.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--out', type=Path, required=True)
parser.add_argument('--source', type=Path, default=Path(__file__).resolve().parents[2])
parser.add_argument('--expect-failure', action='store_true', help='Require a reproduced stale identity (RED).')
args = parser.parse_args()
args.out = args.out.resolve()
assert not args.out.exists(), 'Use a new owned output directory; existing evidence is preserved.'
assert os.environ.get('CARGO_TARGET_DIR'), 'An explicit exclusively leased target is required.'
args.out.mkdir(parents=True)
source = args.source.resolve()
env = dict(os.environ, GIT_OPTIONAL_LOCKS="0")
for key in list(env):
    if key.startswith(('LOCTREE_GIT_', 'LOCTREE_MCP_GIT_', 'LOCTREE_LSP_GIT_')) or key in (
        'LOCTREE_BUILD_VERSION', 'LOCTREE_MCP_BUILD_VERSION', 'LOCTREE_LSP_BUILD_VERSION'
    ):
        del env[key]
projects = [('identity-core', 'loctree-rs', 'LOCTREE', ['loct', 'loctree']),
            ('identity-mcp', 'loctree-mcp', 'LOCTREE_MCP', ['loctree-mcp']),
            ('identity-lsp', 'loctree-lsp', 'LOCTREE_LSP', ['loctree-lsp'])]
rows = []
commands = []

def run(argv, cwd, label, check=True):
    result = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, timeout=180)
    (args.out / (label + '.stdout')).write_bytes(result.stdout)
    (args.out / (label + '.stderr')).write_bytes(result.stderr)
    commands.append(dict(argv=argv, cwd=str(cwd), exit=result.returncode))
    if check:
        assert result.returncode == 0, (label, result.stderr.decode(errors='replace')[-3000:])
    return result


def git(root, *argv):
    return subprocess.check_output(['git', '-C', str(root), *argv], env=env, text=True).strip()


root = args.out / 'first'
root.mkdir()
(root / 'Cargo.toml').write_text('[workspace]\nresolver="2"\nmembers=["identity-core","identity-mcp","identity-lsp"]\n')
(root / 'README.md').write_text('identity fixture\n')
for package, owner, prefix, bins in projects:
    crate = root / package
    (crate / 'src/bin').mkdir(parents=True)
    (crate / 'Cargo.toml').write_text(f'[package]\nname="{package}"\nversion="0.0.0"\nedition="2024"\n')
    shutil.copy2(source / owner / 'build.rs', crate / 'build.rs')
    if (source / owner / 'build').exists():
        shutil.copytree(source / owner / 'build', crate / 'build')
    (crate / 'src/marker.txt').write_text('FIRST')
    for binary in bins:
        (crate / f'src/bin/{binary}.rs').write_text(
            f'fn main() {{ println!("{{}}|{{}}|{{}}|{{}}", env!("{prefix}_GIT_COMMIT"), '
            f'env!("{prefix}_GIT_DIRTY"), env!("CARGO_MANIFEST_DIR"), include_str!("../marker.txt")); }}\n'
        )
run(['cargo', 'generate-lockfile', '--offline'], root, 'fixture-lockfile')
run(['git', 'init', '-q', str(root)], args.out, 'init')
run(['git', 'add', '.'], root, 'initial-add')
run(['git', 'commit', '-qm', 'test: source-bound identity fixture'], root, 'initial-commit')
# Every existing rerun dependency must exist: a missing packed-refs would
# accidentally force a fresh stamp and hide shared-target reuse.
run(['git', 'pack-refs', '--all', '--no-prune'], root, 'pack-refs')


def build(label, work):
    expected = dict(commit=git(work, 'rev-parse', '--short=8', 'HEAD'),
                    dirty='1' if git(work, 'status', '--porcelain') else '0')
    result = run(['cargo', 'build', '--offline', '--locked', '--workspace', '--bins',
                  '--message-format=json', '-vv'], work, label)
    artifacts = {}
    for line in result.stdout.splitlines():
        try:
            value = json.loads(line)
        except (ValueError, UnicodeDecodeError):
            continue
        if value.get('reason') == 'compiler-artifact' and value.get('executable'):
            artifacts[value['target']['name']] = value
    assert len(artifacts) == 4, artifacts.keys()
    for package, owner, prefix, bins in projects:
        for binary in bins:
            artifact = artifacts[binary]
            path = Path(artifact['executable'])
            actual = subprocess.check_output([str(path)], env=env, text=True).strip().split('|')
            marker = (work / package / 'src/marker.txt').read_text()
            bound = actual == [expected['commit'], expected['dirty'], str(work / package), marker]
            rows.append(dict(phase=label, binary=binary, expected=expected,
                             actual=actual, source_bound=bound,
                             source_manifest=str(work / package / 'Cargo.toml'),
                             artifact=artifact, sha256=hashlib.sha256(path.read_bytes()).hexdigest()))
    print(label, expected, 'four source-bound identities:', all(r['source_bound'] for r in rows if r['phase'] == label), flush=True)


try:
    build('first-clean', root)
    (root / 'README.md').write_text('tracked dirty transition\n')
    build('first-tracked-dirty', root)
    (root / 'README.md').write_text('identity fixture\n')
    build('first-clean-again', root)
    (root / 'new-untracked.txt').write_text('untracked dirty transition\n')
    build('first-untracked-dirty', root)
    (root / 'new-untracked.txt').unlink()
    run(['git', 'commit', '--allow-empty', '-qm', 'test: move identity without source changes'], root, 'empty-commit')
    build('first-new-commit', root)
    second = args.out / 'linked'
    run(['git', 'worktree', 'add', '--detach', str(second), 'HEAD'], root, 'linked-add')
    for package, _, _, _ in projects:
        # Real late-created workers can predate the predecessor's last build.
        # Preserve build-input mtimes so a cold timestamp does not mask reuse.
        for old_input in (root / package).rglob('*'):
            rel = old_input.relative_to(root / package)
            new_input = second / package / rel
            if old_input.is_file() and new_input.is_file():
                shutil.copystat(old_input, new_input)
        (second / package / 'src/marker.txt').write_text('SECOND')
    run(['git', 'add', '.'], second, 'linked-stage')
    run(['git', 'commit', '-qm', 'test: distinguish linked source behavior'], second, 'linked-commit')
    build('linked-clean', second)
    build('first-after-linked', root)
finally:
    (args.out / 'receipt.json').write_text(json.dumps(dict(
        source=str(source), target=env['CARGO_TARGET_DIR'], commands=commands, rows=rows,
        automatic_mode=True, stamp_overrides_present=False,
        source_build_scripts={owner: hashlib.sha256((source / owner / 'build.rs').read_bytes()).hexdigest()
                              for _, owner, _, _ in projects}), indent=2) + '\n')
failures = [row for row in rows if not row['source_bound']]
if args.expect_failure:
    assert failures, 'Expected stale identity was not reproduced; do not repair by hypothesis.'
    print('RED reproduced:', len(failures), 'incorrect source identities', flush=True)
else:
    assert not failures, [(row['phase'], row['binary'], row['actual']) for row in failures]
    print('PASS:', len(rows), 'source-bound automatic identities across shared-target transitions', flush=True)
