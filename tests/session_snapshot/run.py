#!/usr/bin/env python3
"""Test byte-copied actual runtime sources in a narrowed workspace, under flock."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tomllib


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--evidence', type=Path, required=True)
    parser.add_argument('--label', required=True)
    parser.add_argument('--root', action='store_true')
    parser.add_argument('--target', type=Path, required=True)
    parser.add_argument('cargo_args', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    workspace = evidence / (args.label + '-workspace')
    hashes = {}

    def read(relative):
        data = (root / relative).read_bytes()
        hashes[str(relative)] = hashlib.sha256(data).hexdigest()
        return data

    manifest = read('Cargo.toml').decode()
    lock_data = read('Cargo.lock')
    if not args.root:
        workspace.mkdir(exist_ok=False)
        for crate in ('nsite-deck', 'myco-napplet-runtime'):
            for source in sorted((root / crate).rglob('*')):
                if source.is_file() and 'target' not in source.relative_to(root / crate).parts:
                    relative = source.relative_to(root)
                    dest = workspace / relative
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    dest.write_bytes(read(relative))
                    assert dest.read_bytes() == source.read_bytes()
        members = [line for line in manifest.splitlines() if line.startswith('members = [')]
        assert len(members) == 1 and members[0].endswith(']')
        (workspace / 'Cargo.toml').write_text(manifest.replace(members[0], 'members = ["nsite-deck", "myco-napplet-runtime"]', 1))
        (workspace / 'Cargo.lock').write_bytes(lock_data)
    cargo_args = args.cargo_args
    if cargo_args[:1] == ['--']:
        cargo_args = cargo_args[1:]
    command = ['cargo'] + cargo_args
    env = os.environ.copy()
    env.update(CARGO_BUILD_JOBS='1', CARGO_INCREMENTAL='0', CARGO_PROFILE_DEV_DEBUG='0',
               CARGO_PROFILE_TEST_DEBUG='0', CARGO_TARGET_DIR=str(args.target.resolve()))
    (evidence / (args.label + '-source-hashes.json')).write_text(json.dumps(hashes, indent=2) + '\n')
    with (root.parent / '.myco-heavy-build.lock').open('a') as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        with (evidence / (args.label + '-resources.log')).open('w') as log:
            for cmd in (['free', '-m'], ['df', '-h', str(evidence)], ['ps', '-eo', 'pid,rss,comm,args', '--sort=-rss']):
                subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT, check=True)
        with (evidence / (args.label + '.log')).open('w') as log:
            log.write('CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 ' + ' '.join(command) + '\n')
            log.flush()
            result = subprocess.run(command, cwd=root if args.root else workspace,
                                    env=env, stdout=log, stderr=subprocess.STDOUT)
            code = result.returncode
            if not args.root and code == 0:
                def identity(pkg):
                    return tuple(pkg.get(k) for k in ('name', 'version', 'source', 'checksum'))
                original = {identity(pkg) for pkg in tomllib.loads(lock_data.decode())['package']}
                resolved_data = (workspace / 'Cargo.lock').read_bytes()
                resolved = tomllib.loads(resolved_data.decode())
                assert all(identity(pkg) in original for pkg in resolved['package'] if 'source' in pkg), 'external dependency drift'
                (evidence / (args.label + '-resolved.lock')).write_bytes(resolved_data)
                log.write('\nVerified external dependency versions/sources/checksums against original lock.\n')
    (evidence / (args.label + '.exit')).write_text(str(code) + '\n')
    print((evidence / (args.label + '.log')).read_text(), end='')
    raise SystemExit(code)


if __name__ == '__main__':
    main()
