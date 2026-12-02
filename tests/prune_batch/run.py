#!/usr/bin/env python3
"""Exercise exact baseline keep-set expression or optimized helper; no core/FIPS build."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess


def section(text, start, end):
    assert text.count(start) == text.count(end) == 1, 'ambiguous source anchors'
    a, b = text.index(start), text.index(end)
    assert a < b
    return text[a:b]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--evidence', type=Path, required=True)
    parser.add_argument('--label', required=True)
    parser.add_argument('--clippy', action='store_true')
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    source = (root / 'myco-core/src/neighbor/data.rs').read_text()
    tests = Path(__file__).with_name('tests.rs').read_text()
    prefix = '''use std::collections::{BTreeMap, HashMap, HashSet};
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct NeighborhoodId([u8; 32]);
type Held = ();
'''
    blob_region = section(source, 'fn is_blob(key:', '/// What one neighborhood keeps')
    blob = blob_region[:blob_region.index('\n}\n') + 3]
    signature = '''fn run_keeps(events: HashSet<NeighborhoodId>,
keys: &BTreeMap<String, BTreeMap<NeighborhoodId, Held>>,
visits: &std::cell::Cell<usize>) -> HashMap<NeighborhoodId, HashSet<[u8; 32]>> {
'''
    if 'fn event_prune_keeps<' in source:
        assert source.count('let keeps = event_prune_keeps(events, table.keys.iter());') == 1, 'helper must be wired into prune_now'
        algorithm = section(source, 'fn event_prune_keeps<', '/// What one neighborhood keeps')
        adapter = signature + '''event_prune_keeps(events, keys.iter().inspect(|_| visits.set(visits.get() + 1)))
}
'''
    else:
        # Keep the original expression byte-for-byte. CountedKeys only observes
        # its iterator; membership, filtering and hex decoding remain original.
        algorithm = '''struct CountedKeys<'a> {
keys: &'a BTreeMap<String, BTreeMap<NeighborhoodId, Held>>,
visits: &'a std::cell::Cell<usize>,
}
impl CountedKeys<'_> {
fn iter(&self) -> impl Iterator<Item = (&String, &BTreeMap<NeighborhoodId, Held>)> {
self.keys.iter().inspect(|_| self.visits.set(self.visits.get() + 1))
}
}
struct Table<'a> { keys: CountedKeys<'a> }
'''
        exact = section(source, '            let keeps: Vec<(NeighborhoodId, HashSet<[u8; 32]>)>', '            // Kept again since:')
        adapter = signature + 'let table = Table { keys: CountedKeys { keys, visits } };\n' + exact + 'keeps.into_iter().collect()\n}\n'
    generated = prefix + blob + algorithm + adapter + '\n' + tests
    workspace = evidence / ('harness-' + args.label)
    (workspace / 'src').mkdir(parents=True, exist_ok=True)
    (workspace / 'src/lib.rs').write_text('#![cfg(test)]\n' + generated)
    (workspace / 'Cargo.toml').write_text('[package]\nname="prune-batch-source-check"\nversion="0.0.0"\nedition="2021"\n[dependencies]\nhex="=0.4.3"\n[workspace]\n')
    (evidence / (args.label + '-data.rs')).write_text(source)
    (evidence / (args.label + '-tests.rs')).write_text(tests)
    hashes = {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest() for p in
              [root / 'myco-core/src/neighbor/data.rs', Path(__file__), Path(__file__).with_name('tests.rs')]}
    hashes['extracted.rs'] = hashlib.sha256(('#![cfg(test)]\n' + generated).encode()).hexdigest()
    (evidence / (args.label + '-hashes.json')).write_text(json.dumps(hashes, indent=2) + '\n')
    env = os.environ.copy()
    env.update(CARGO_BUILD_JOBS='1', CARGO_INCREMENTAL='0', CARGO_PROFILE_DEV_DEBUG='0', CARGO_PROFILE_TEST_DEBUG='0')
    command = ['cargo', 'clippy', '--offline', '--all-targets', '--', '-D', 'warnings'] if args.clippy else ['cargo', 'test', '--offline', '--', '--nocapture']
    with (root.parent / '.myco-heavy-build.lock').open('a') as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        with (evidence / (args.label + '-resources.log')).open('w') as log:
            for cmd in (['free', '-m'], ['df', '-h', str(evidence)], ['ps', '-eo', 'pid,rss,comm,args']):
                subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT, check=True)
        with (evidence / (args.label + '.log')).open('w') as log:
            log.write('CARGO_BUILD_JOBS=1 ' + ' '.join(command) + '\n')
            log.flush()
            result = subprocess.run(command, cwd=workspace, env=env, stdout=log, stderr=subprocess.STDOUT)
    (evidence / (args.label + '.exit')).write_text(str(result.returncode) + '\n')
    print((evidence / (args.label + '.log')).read_text(), end='')
    raise SystemExit(result.returncode)


if __name__ == '__main__':
    main()
