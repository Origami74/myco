#!/usr/bin/env python3
"""Exact-read algorithmic budget or full runtime tests in a reduced workspace."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tomllib


def section(text, start, end):
    if text.count(start) != 1 or text.count(end) != 1:
        raise ValueError(f'missing/ambiguous source anchors: {start!r}, {end!r}')
    a, b = text.index(start), text.index(end)
    if b <= a:
        raise ValueError('reversed source anchors')
    return text[a:b]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--evidence', type=Path, required=True)
    p.add_argument('--label', required=True)
    p.add_argument('--mode', choices=['budget', 'runtime', 'root'], default='budget')
    p.add_argument('--target', type=Path)
    p.add_argument('cargo_args', nargs=argparse.REMAINDER)
    args = p.parse_args()
    root = Path(__file__).resolve().parents[2]
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    hashes = {}

    def read(relative):
        data = (root / relative).read_bytes()
        hashes[str(relative)] = hashlib.sha256(data).hexdigest()
        return data

    route = read('myco-napplet-runtime/src/nap/neighbor/route.rs').decode()
    exact = section(route, 'pub async fn read(\n', '/// Follow `addresses` for a subscription already open')
    for name in ('run.py', 'budget.rs'):
        read('tests/neighbor_read_dedup/' + name)
    read('myco-napplet-runtime/tests/neighbor_read_dedup.rs')
    read('Cargo.toml')
    lock_data = read('Cargo.lock')
    lock = tomllib.loads(lock_data.decode())
    workspace = evidence / ('workspace-' + args.mode)
    workspace.mkdir(exist_ok=True)
    env = os.environ.copy()
    env.update(CARGO_BUILD_JOBS='1', CARGO_INCREMENTAL='0',
               CARGO_PROFILE_DEV_DEBUG='0', CARGO_PROFILE_TEST_DEBUG='0')
    if args.target:
        env['CARGO_TARGET_DIR'] = str(args.target.resolve())
    cargo_args = args.cargo_args
    if cargo_args[:1] == ['--']:
        cargo_args = cargo_args[1:]
    if args.mode == 'budget':
        source = (root / 'tests/neighbor_read_dedup/budget.rs').read_text()
        if source.count('// EXACT_READ') != 1:
            raise ValueError('budget insertion anchor missing/ambiguous')
        source = source.replace('// EXACT_READ', exact)
        extracted = evidence / (args.label + '-extracted.rs')
        extracted.write_text(source)
        hashes['extracted.rs'] = hashlib.sha256(source.encode()).hexdigest()
        commands = [['rustc', '--edition=2021', '--test', str(extracted), '-o', str(workspace / 'budget')],
                    [str(workspace / 'budget'), '--nocapture']]
    else:
        if args.mode == 'runtime':
            # Fresh destination refuses mixed trees. All crate files are byte copies
            # from THIS worktree, not from another optimization candidate.
            if any(workspace.iterdir()):
                raise ValueError('runtime destination must be fresh; choose fresh evidence')
            for crate in ('nsite-deck', 'myco-napplet-runtime'):
                for src in sorted((root / crate).rglob('*')):
                    if src.is_file() and 'target' not in src.relative_to(root / crate).parts:
                        relative = src.relative_to(root)
                        dst = workspace / relative
                        dst.parent.mkdir(parents=True, exist_ok=True)
                        dst.write_bytes(read(relative))
                        assert dst.read_bytes() == src.read_bytes()
            manifest = (root / 'Cargo.toml').read_text()
            members = [line for line in manifest.splitlines() if line.startswith('members = [')]
            if len(members) != 1 or not members[0].endswith(']'):
                raise ValueError('workspace members must be a unique single-line array')
            (workspace / 'Cargo.toml').write_text(manifest.replace(members[0], 'members = ["nsite-deck", "myco-napplet-runtime"]', 1))
            (workspace / 'Cargo.lock').write_bytes(lock_data)
        commands = [['cargo'] + (cargo_args or ['test', '--offline', '-p', 'myco-napplet-runtime'])]
    (evidence / (args.label + '-source-hashes.json')).write_text(json.dumps(hashes, indent=2) + '\n')
    with (root.parent / '.myco-heavy-build.lock').open('a') as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        with (evidence / (args.label + '-resources.log')).open('w') as log:
            for command in (['free', '-m'], ['df', '-h', str(evidence)], ['ps', '-eo', 'pid,rss,comm,args', '--sort=-rss']):
                subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=True)
        with (evidence / (args.label + '.log')).open('w') as log:
            code = 0
            for command in commands:
                log.write('CARGO_BUILD_JOBS=1 ' + ' '.join(command) + '\n')
                log.flush()
                result = subprocess.run(command, cwd=root if args.mode == 'root' else workspace,
                                        env=env, stdout=log, stderr=subprocess.STDOUT)
                code = result.returncode
                if code:
                    break
            if args.mode == 'runtime' and code == 0:
                resolved = tomllib.loads((workspace / 'Cargo.lock').read_text())
                def identity(pkg):
                    return tuple(pkg.get(k) for k in ('name', 'version', 'source', 'checksum'))
                original = {identity(pkg) for pkg in lock['package']}
                assert all(identity(pkg) in original for pkg in resolved['package'] if 'source' in pkg), 'locked dependency drift'
                (evidence / (args.label + '-resolved.lock')).write_bytes((workspace / 'Cargo.lock').read_bytes())
                log.write('\nVerified resolved external package versions/sources/checksums against project lock.\n')
    (evidence / (args.label + '.exit')).write_text(str(code) + '\n')
    print((evidence / (args.label + '.log')).read_text(), end='')
    raise SystemExit(code)


if __name__ == '__main__':
    main()
