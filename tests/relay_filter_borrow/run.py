#!/usr/bin/env python3
"""Run exact-source filter/allocation tests or the unmodified runtime without FIPS."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tomllib


def section(text, start, end):
    if text.count(start) != 1 or text.count(end) != 1:
        raise ValueError(f"source boundary is missing or ambiguous: {start!r}, {end!r}")
    return text[text.index(start):text.index(end, text.index(start))]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--evidence', type=Path, required=True)
    parser.add_argument('--label', required=True)
    parser.add_argument('--mode', choices=['small', 'runtime', 'root'], default='small')
    parser.add_argument('--target', type=Path)
    parser.add_argument('cargo_args', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.update(CARGO_BUILD_JOBS='1', CARGO_INCREMENTAL='0',
               CARGO_PROFILE_DEV_DEBUG='0', CARGO_PROFILE_TEST_DEBUG='0')
    if args.target:
        env['CARGO_TARGET_DIR'] = str(args.target.resolve())
    cargo_args = args.cargo_args
    if cargo_args[:1] == ['--']:
        cargo_args = cargo_args[1:]
    with (root.parent / '.myco-heavy-build.lock').open('a') as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        with (evidence / f'{args.label}-resources.log').open('w') as log:
            for command in (['free', '-m'], ['df', '-h', str(evidence)],
                            ['ps', '-eo', 'pid,rss,comm,args', '--sort=-rss']):
                subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=True)
        workspace = evidence / ('workspace-' + args.mode)
        workspace.mkdir(exist_ok=True)
        if args.mode == 'runtime':
            # Refuse stale copied files rather than silently testing a mixed tree.
            for crate in ('nsite-deck', 'myco-napplet-runtime'):
                for copied in (workspace / crate).rglob('*'):
                    if copied.is_file() and 'target' not in copied.relative_to(workspace / crate).parts:
                        if not (root / copied.relative_to(workspace)).is_file():
                            raise ValueError(f'stale runtime copy; use a fresh evidence directory: {copied}')
        manifest = (root / 'Cargo.toml').read_text()
        lock = tomllib.loads((root / 'Cargo.lock').read_text())
        hashes = {}
        def read(relative):
            data = (root / relative).read_bytes()
            hashes[str(relative)] = hashlib.sha256(data).hexdigest()
            return data.decode()
        if args.mode == 'small':
            versions = {p['name']: p['version'] for p in lock['package']
                        if p['name'] in ('nostr', 'serde', 'serde_json')}
            (workspace / 'src').mkdir(exist_ok=True)
            (workspace / 'Cargo.toml').write_text('''[workspace]
[package]
name = "relay-filter-borrow"
version = "0.0.0"
edition = "2021"
[dependencies]
''' + f'serde = {{ version = "={versions["serde"]}", features = ["derive"] }}\n'
                + f'serde_json = "={versions["serde_json"]}"\n'
                + f'nostr = {{ version = "={versions["nostr"]}", default-features = false, features = ["std", "nip44", "nip59"] }}\n')
            relay = read('myco-napplet-runtime/src/nap/relay.rs')
            seams = read('myco-napplet-runtime/src/seams.rs')
            source = '#![cfg(test)]\nuse nostr::Filter;\n'
            source += section(seams, '#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]\npub struct Envelope', '/// What a live [`CvmRelays::listen`]')
            source += section(relay, 'pub(crate) fn filters_from(', '#[cfg(test)]\nmod tests {')
            marker = '// Borrowed filter differential coverage.'
            if marker in relay:
                source += relay[relay.index(marker):]
            source += '\n#[cfg(test)]\nmod allocation;\n'
            (workspace / 'src/lib.rs').write_text(source)
            (evidence / f'{args.label}-extracted.rs').write_text(source)
            shutil.copyfile(Path(__file__).with_name('allocation.rs'), workspace / 'src/allocation.rs')
        elif args.mode == 'runtime':
            for crate in ('nsite-deck', 'myco-napplet-runtime'):
                for path in (root / crate).rglob('*'):
                    if path.is_file() and 'target' not in path.relative_to(root / crate).parts:
                        relative = path.relative_to(root)
                        destination = workspace / relative
                        destination.parent.mkdir(parents=True, exist_ok=True)
                        destination.write_bytes(read(relative).encode())
            start = manifest.index('members = [')
            end = manifest.index(']', start) + 1
            (workspace / 'Cargo.toml').write_text(manifest[:start] +
                'members = ["nsite-deck", "myco-napplet-runtime"]' + manifest[end:])
        # Seed resolution with the actual project lock, keeping transitive versions too.
        shutil.copyfile(root / 'Cargo.lock', workspace / 'Cargo.lock')
        for relative in ('Cargo.toml', 'Cargo.lock', 'tests/relay_filter_borrow/run.py',
                         'tests/relay_filter_borrow/allocation.rs'):
            read(relative)
        (evidence / f'{args.label}-source-hashes.json').write_text(json.dumps(hashes, indent=2) + '\n')
        with (evidence / f'{args.label}.log').open('w') as log:
            log.write('CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 DEBUG=0 cargo ' + ' '.join(cargo_args) + '\n')
            log.flush()
            result = subprocess.run(['cargo'] + cargo_args, cwd=root if args.mode == 'root' else workspace,
                                    env=env, stdout=log, stderr=subprocess.STDOUT)
            if args.mode != 'root' and result.returncode == 0:
                resolved = tomllib.loads((workspace / 'Cargo.lock').read_text())
                def identity(package):
                    return tuple(package.get(key) for key in ('name', 'version', 'source', 'checksum'))
                locked = {identity(package) for package in lock['package']}
                external = [package for package in resolved['package'] if 'source' in package]
                assert all(identity(package) in locked for package in external), 'dependency drift from project Cargo.lock'
                log.write('\nVerified all resolved external packages against project Cargo.lock.\n')
                (evidence / f'{args.label}-resolved.lock').write_bytes((workspace / 'Cargo.lock').read_bytes())
        (evidence / f'{args.label}.exit').write_text(str(result.returncode) + '\n')
        print((evidence / f'{args.label}.log').read_text(), end='')
        raise SystemExit(result.returncode)


if __name__ == '__main__':
    main()
