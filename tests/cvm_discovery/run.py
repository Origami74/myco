#!/usr/bin/env python3
"""Exercise exact discovery source with real nostr types in a small offline crate."""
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
    parser.add_argument('--evidence', required=True, type=Path)
    parser.add_argument('--label', required=True)
    parser.add_argument('--target', required=True, type=Path)
    parser.add_argument('--revision', help='Replay discovery source from this git revision (tests stay current)')
    parser.add_argument('cargo_args', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    crate = evidence / (args.label + '-crate')
    (crate / 'src').mkdir(parents=True, exist_ok=False)
    hashes = {}

    def snapshot(path):
        if args.revision and path == 'myco-napplet-runtime/src/nap/cvm.rs':
            data = subprocess.check_output(['git', 'show', args.revision + ':' + path], cwd=root)
        else:
            data = (root / path).read_bytes()
        hashes[path] = hashlib.sha256(data).hexdigest()
        dest = crate / 'snapshot' / path
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data)
        return data.decode()

    source = snapshot('myco-napplet-runtime/src/nap/cvm.rs')
    tests = snapshot('tests/cvm_discovery/tests.rs')
    snapshot('tests/cvm_discovery/run.py')
    lock = snapshot('Cargo.lock')
    start = source.index('#[derive(Debug)]\nstruct Found {')
    end = source.index('\n/// CEP-17: where each server reads', start)
    extracted = source[start:end]
    constants = '\n'.join(line for line in source.splitlines() if line.startswith(('pub const ANNOUNCEMENT_KINDS:', 'const KIND_SERVER:')))
    (crate / 'src/lib.rs').write_text('#![cfg(test)]\nuse std::collections::HashMap;\nuse nostr::{Event, PublicKey, Timestamp};\nuse serde_json::{json, Value};\n' + constants + '\n' + extracted + '\n#[cfg(test)]\nmod tests {\nuse super::*;\n' + tests + '\n}\n')
    hashes['extracted-source'] = hashlib.sha256(extracted.encode()).hexdigest()
    (crate / 'Cargo.toml').write_text('''[package]
name = "cvm-discovery-probe"
version = "0.0.0"
edition = "2021"
[workspace]
[dependencies]
nostr = { version = "=0.44.3", default-features = false, features = ["std", "nip44", "nip59"] }
serde_json = "=1.0.150"
[profile.dev]
debug = 0
incremental = false
[profile.test]
debug = 0
incremental = false
''')
    (crate / 'Cargo.lock').write_text(lock)
    (evidence / (args.label + '-hashes.json')).write_text(json.dumps(hashes, indent=2) + '\n')
    extra = args.cargo_args
    if extra[:1] == ['--']:
        extra = extra[1:]
    command = ['cargo'] + (extra or ['test', '--offline', '--', '--nocapture'])
    env = dict(os.environ, CARGO_BUILD_JOBS='1', CARGO_INCREMENTAL='0', CARGO_PROFILE_DEV_DEBUG='0', CARGO_PROFILE_TEST_DEBUG='0', CARGO_TARGET_DIR=str(args.target.resolve()))
    with (root.parent / '.myco-heavy-build.lock').open('a') as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        with (evidence / (args.label + '-resources.log')).open('w') as log:
            for cmd in (['free', '-m'], ['df', '-h', str(evidence)], ['ps', '-eo', 'pid,rss,args', '--sort=-rss']):
                subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT, check=True)
        with (evidence / (args.label + '.log')).open('w') as log:
            log.write('CARGO_BUILD_JOBS=1 ' + ' '.join(command) + '\n')
            log.flush()
            code = subprocess.run(command, cwd=crate, env=env, stdout=log, stderr=subprocess.STDOUT).returncode
    resolved = tomllib.loads((crate / 'Cargo.lock').read_text())
    original = tomllib.loads(lock)
    identity = lambda p: tuple(p.get(k) for k in ('name', 'version', 'source', 'checksum'))
    allowed = {identity(p) for p in original['package']}
    assert all(identity(p) in allowed for p in resolved['package'] if 'source' in p), 'dependency drift'
    (evidence / (args.label + '.exit')).write_text(str(code) + '\n')
    print((evidence / (args.label + '.log')).read_text(), end='')
    raise SystemExit(code)


if __name__ == '__main__':
    main()
