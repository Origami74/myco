#!/usr/bin/env python3
"""Compile full exact-source host/store/id with real runtime/deck dependencies."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tomllib

p = argparse.ArgumentParser(description=__doc__)
p.add_argument('--evidence', type=Path, required=True)
p.add_argument('--label', required=True)
p.add_argument('--root-check', action='store_true')
p.add_argument('cargo_args', nargs=argparse.REMAINDER)
a = p.parse_args()
if not a.label or a.label in ('.', '..') or Path(a.label).name != a.label:
    p.error('--label must be a nonempty single filename component (not . or ..)')
root = Path(__file__).resolve().parents[2]
with (root.parent / '.myco-heavy-build.lock').open('a') as guard:
    fcntl.flock(guard, fcntl.LOCK_EX)
    e = a.evidence.resolve()
    e.mkdir(parents=True, exist_ok=True)
    w = e / 'workspace'
    w.mkdir(exist_ok=True)
    hashes = {}
    def copy(rel, dest):
        data = (root / rel).read_bytes()
        hashes[str(rel)] = hashlib.sha256(data).hexdigest()
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data)

    for crate in ('myco-napplet-runtime', 'nsite-deck'):
        for src in sorted((root / crate).rglob('*')):
            if src.is_file() and 'target' not in src.relative_to(root).parts:
                copy(src.relative_to(root), w / src.relative_to(root))
    manifest = (root / 'Cargo.toml').read_text()
    members = next(line for line in manifest.splitlines() if line.startswith('members = ['))
    (w / 'Cargo.toml').write_text(manifest.replace(members, 'members = ["myco-napplet-runtime", "nsite-deck", "focused"]'))
    copy(Path('Cargo.lock'), w / 'Cargo.lock')
    for name in ('host', 'store', 'id'):
        copy(Path(f'myco-core/src/neighbor/{name}.rs'), w / f'focused/src/neighbor/{name}.rs')
    copy(Path('tests/neighbor_token_batch/seams.rs'), w / 'focused/src/lib.rs')
    (w / 'focused/Cargo.toml').write_text('''[package]
name = "neighbor-token-batch-focused"
version = "0.0.0"
edition = "2021"
[dependencies]
myco-napplet-runtime = { path = "../myco-napplet-runtime" }
nsite-deck = { path = "../nsite-deck", features = ["testing"] }
async-trait.workspace = true
nostr.workspace = true
serde.workspace = true
serde_json.workspace = true
sha2.workspace = true
hex.workspace = true
chacha20poly1305.workspace = true
anyhow.workspace = true
tracing.workspace = true
tokio.workspace = true
''')
    (e / (a.label + '-source-hashes.json')).write_text(json.dumps(hashes, indent=2) + '\n')
    env = dict(os.environ, CARGO_BUILD_JOBS='1', CARGO_INCREMENTAL='0', CARGO_PROFILE_DEV_DEBUG='0', CARGO_PROFILE_TEST_DEBUG='0', CARGO_TARGET_DIR=str(e / 'target'))
    args = a.cargo_args
    if args[:1] == ['--']:
        args = args[1:]
    cmd = ['cargo'] + (args or ['test', '--offline', '-p', 'neighbor-token-batch-focused'])
    if a.root_check:
        cmd = ['cargo', 'test', '--offline', '-p', 'myco-core', '--lib', 'neighbor::host::tests']
    with (e / (a.label + '-resources.log')).open('w') as log:
        for command in (['free', '-m'], ['df', '-h', str(e)], ['ps', '-eo', 'pid,rss,comm,args', '--sort=-rss']):
            subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=True)
    with (e / (a.label + '.log')).open('w') as log:
        log.write('CARGO_BUILD_JOBS=1 ' + ' '.join(cmd) + '\n')
        log.flush()
        code = subprocess.run(cmd, cwd=root if a.root_check else w, env=env, stdout=log, stderr=subprocess.STDOUT).returncode
    if not a.root_check:
        original = tomllib.loads((root / 'Cargo.lock').read_text())
        resolved = tomllib.loads((w / 'Cargo.lock').read_text())
        def identity(pkg):
            return tuple(pkg.get(k) for k in ('name', 'version', 'source', 'checksum'))
        known = {identity(pkg) for pkg in original['package']}
        assert all(identity(pkg) in known for pkg in resolved['package'] if 'source' in pkg), 'external dependency drift'
        (e / (a.label + '-resolved.lock')).write_bytes((w / 'Cargo.lock').read_bytes())
    (e / (a.label + '.exit')).write_text(str(code) + '\n')
    print((e / (a.label + '.log')).read_text(), end='')
raise SystemExit(code)
