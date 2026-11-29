#!/usr/bin/env python3
"""Std-only exact-source eviction regression: python3 scripts/test-event-eviction.py.

Requires git and rustc on PATH (or GIT/RUSTC). No Cargo dependencies. Pass
--baseline to demonstrate the allocation regression against the pinned original.
Pass --output DIR to retain generated source/binary and provenance. Compilation
uses MYCO_BUILD_LOCK (default ../.myco-heavy-build.lock), never a coding lock.
"""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = 'myco-core/src/neighbor/data.rs'
BASE = 'f18b5eacf38776a214cbf3d7779fe2207580cbee'
EVICT_SHA = 'a509061404f20ce5a11ab82e9f937ffa08412d1e9a2267e8eb63c3f94524324a'


def block(source, signature):
    # These items close on their declaration's indentation. Reject ambiguous
    # extraction instead of silently compiling an imitation or stale copy.
    matches = list(re.finditer(r'^' + re.escape(signature) + r'[^\n]*\n', source, re.M))
    assert len(matches) == 1, (signature, len(matches))
    start = matches[0].start()
    indent = signature[:len(signature) - len(signature.lstrip())]
    end = re.search(r'^' + indent + r'}$', source[matches[0].end():], re.M)
    assert end, signature
    return source[start:matches[0].end() + end.end()]


def generate(source, baseline):
    items = ['use std::collections::{BTreeMap, HashMap};',
             'type NeighborhoodId = [u8; 32];']
    for name in ['Provenance', 'Quota', 'Held', 'Usage', 'Table']:
        signature = ('pub ' if name in ['Provenance', 'Quota'] else '') + 'struct ' + name + ' {'
        item = block(source, signature)
        item = re.sub(r'^\s*#\[serde[^\n]*\]\n', '', item, flags=re.M)
        items.append('#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]' if name != 'Table'
                     else '#[derive(Debug, Clone, Default, PartialEq, Eq)]')
        items.append(item)
    items += [block(source, 'fn is_blob('), 'impl Held {',
              block(source, '    fn provenance('), '}', 'impl Table {']
    for name in ['get', 'insert', 'remove', 'evict']:
        items.append(block(source, '    fn ' + name + '('))
    items += [block(baseline, '    fn evict(').replace('fn evict(', 'fn baseline_evict(', 1), '}']
    # Execute the native correctness module verbatim too. Only the ID factory
    # is substituted: hashing/hex parsing is outside this table-only harness.
    current = (ROOT / SOURCE).read_text()
    if 'mod eviction_tests {' in current:
        items += ['fn eviction_test_id(byte: u8) -> NeighborhoodId { [byte; 32] }',
                  block(current, 'mod eviction_tests {')]
    return '\n'.join(items) + '\n' + (ROOT / 'scripts/event-eviction-tests.rs').read_text()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--baseline', action='store_true')
    parser.add_argument('--output', type=Path)
    args = parser.parse_args()
    baseline = subprocess.check_output([os.environ.get('GIT', 'git'), 'show', f'{BASE}:{SOURCE}'], cwd=ROOT, text=True)
    assert hashlib.sha256(block(baseline, '    fn evict(').encode()).hexdigest() == EVICT_SHA
    current = (ROOT / SOURCE).read_text()
    # The standalone tests depend on these unmodified source methods/types.
    for sig in ['pub struct Provenance {', 'pub struct Quota {', 'struct Held {',
                'struct Usage {', 'struct Table {', 'fn is_blob(', '    fn provenance(',
                '    fn get(', '    fn insert(', '    fn remove(']:
        assert block(current, sig) == block(baseline, sig), f'adapt harness for changed {sig}'
    selected = baseline if args.baseline else current
    with tempfile.TemporaryDirectory(prefix='myco-event-eviction-') as tmp:
        out = (args.output or Path(tmp)).resolve()
        out.mkdir(parents=True, exist_ok=True)
        rust = out / 'event-eviction.rs'
        rust.write_text(generate(selected, baseline))
        print(f'base={BASE} mode={"baseline" if args.baseline else "current"} source_sha256={hashlib.sha256(selected.encode()).hexdigest()}', flush=True)
        print(f'exact_source={rust}', flush=True)
        lock = Path(os.environ.get('MYCO_BUILD_LOCK', str(ROOT.parent / '.myco-heavy-build.lock')))
        with lock.open('a') as handle:
            fcntl.flock(handle, fcntl.LOCK_EX)
            subprocess.run([os.environ.get('RUSTC', 'rustc'), '--edition=2021', '--test', str(rust), '-o', str(out / 'event-eviction')], check=True, env={**os.environ, 'CARGO_BUILD_JOBS': '1'})
        return subprocess.run([str(out / 'event-eviction'), '--test-threads=1', '--nocapture']).returncode


if __name__ == '__main__':
    raise SystemExit(main())
