#!/usr/bin/env python3
"""Exercise verbatim settings/catalog/type source with the real runtime, without FIPS."""
import argparse
import fcntl
import hashlib
import json
import os
import re
from pathlib import Path
import shutil
import subprocess


def section(text, start, end):
    return text[text.index(start):text.index(end, text.index(start))]


def sync_dependency(source, destination):
    """Mirror generated dependency sources, preserving any build target directories."""
    destination.mkdir(parents=True, exist_ok=True)
    for entry in destination.iterdir():
        if entry.name != 'target' and not (source / entry.name).exists():
            if entry.is_dir() and not entry.is_symlink():
                shutil.rmtree(entry)
            else:
                entry.unlink()
    for entry in source.iterdir():
        if entry.name == 'target':
            continue
        target = destination / entry.name
        if entry.is_dir():
            sync_dependency(entry, target)
        else:
            shutil.copyfile(entry, target)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--evidence', type=Path, required=True)
    parser.add_argument('--label', required=True)
    parser.add_argument('--root', action='store_true')
    parser.add_argument('cargo_args', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.update(CARGO_BUILD_JOBS='1', CARGO_INCREMENTAL='0',
               CARGO_PROFILE_DEV_DEBUG='0', CARGO_PROFILE_TEST_DEBUG='0',
               CARGO_TARGET_DIR='/var/lib/hermes/workspace/resource-check-evidence-20261128/target')
    cargo_args = args.cargo_args[1:] if args.cargo_args[:1] == ['--'] else args.cargo_args
    with (root.parent / '.myco-heavy-build.lock').open('a') as guard:
        fcntl.flock(guard, fcntl.LOCK_EX)
        with (evidence / f'{args.label}-resources.log').open('w') as log:
            for check in (['free', '-m'], ['df', '-h', str(evidence)],
                          ['ps', '-eo', 'pid,comm,rss,args', '--sort=-rss']):
                subprocess.run(check, stdout=log, stderr=subprocess.STDOUT, check=True)
        tests = (root / 'myco-core/src/intent/tests.rs').read_text()
        marker = '// Settings projection differential coverage.'
        if tests.count(marker) != 1:
            raise ValueError('expected exactly one differential coverage marker')
        differential = tests[tests.index(marker):]
        for name in (
            'settings_projection_matches_catalog_for_titles_pointers_authors_and_defaults',
            'settings_projection_matches_catalog_for_missing_roles_kinds_and_library_order',
            'settings_projection_keeps_distinct_entries_but_deduplicates_each_entries_roles',
        ):
            pattern = r'#\[test\]\s*fn\s+' + re.escape(name) + r'\s*\('
            if len(re.findall(pattern, differential)) != 1:
                raise ValueError(f'expected exactly one differential test: {name}')
        workspace = evidence / 'workspace'
        workspace.mkdir(exist_ok=True)
        hashes = {}
        for crate in ('nsite-deck', 'myco-napplet-runtime'):
            sync_dependency(root / crate, workspace / crate)
            source_files = {p.relative_to(root / crate) for p in (root / crate).rglob('*')
                            if p.is_file() and 'target' not in p.relative_to(root / crate).parts}
            copied_files = {p.relative_to(workspace / crate) for p in (workspace / crate).rglob('*')
                            if p.is_file() and 'target' not in p.relative_to(workspace / crate).parts}
            assert source_files == copied_files, f'dependency file set differs: {crate}'
            for source in (root / crate).rglob('*'):
                if source.is_file() and 'target' not in source.parts:
                    relative = source.relative_to(root)
                    assert source.read_bytes() == (workspace / relative).read_bytes()
                    hashes[str(relative)] = hashlib.sha256(source.read_bytes()).hexdigest()
        manifest = (root / 'Cargo.toml').read_text()
        start = manifest.index('members = [')
        end = manifest.index(']', start) + 1
        (workspace / 'Cargo.toml').write_text(manifest[:start] +
            'members = ["nsite-deck", "myco-napplet-runtime", "settings-projection"]' + manifest[end:])
        shutil.copyfile(root / 'Cargo.lock', workspace / 'Cargo.lock')
        harness = workspace / 'settings-projection'
        (harness / 'src').mkdir(parents=True, exist_ok=True)
        (harness / 'Cargo.toml').write_text('''[package]
name = "settings-projection"
version = "0.0.0"
edition = "2021"
[dependencies]
myco-napplet-runtime = { path = "../myco-napplet-runtime" }
serde = { workspace = true }
serde_json = { workspace = true }
nostr = { workspace = true }
''')
        intent = (root / 'myco-core/src/intent.rs').read_text()
        content = (root / 'myco-core/src/content.rs').read_text()
        source = '''use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};
use myco_napplet_runtime::manifest::Archetype;
use myco_napplet_runtime::nap::intent::{self as nap_intent, IntentHandler, IntentCatalogSnapshot};
'''
        source += section(content, '#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]\n#[serde(rename_all = "lowercase")]\npub enum LibraryKind', 'impl LibraryArchetype')
        source += section(intent, '/// The key of Myco\'s own handler', '/// How long a payload waits')
        source += section(intent, '/// The handler key for a napplet:', '/// Who sent a request,')
        source += section(intent, '/// Myco\'s own handlers.', '/// Fill in the archetypes')
        source += section(intent, '/// Settings › Default apps:', '#[cfg(test)]\nmod tests;')
        source += '\n#[cfg(test)]\nmod tests {\nuse super::*;\n'
        source += differential
        source += '\n}\n#[cfg(test)]\nmod allocation;\n'
        (harness / 'src/lib.rs').write_text(source)
        shutil.copyfile(Path(__file__).with_name('allocation.rs'), harness / 'src/allocation.rs')
        for relative in ('myco-core/src/intent.rs', 'myco-core/src/intent/tests.rs', 'myco-core/src/content.rs',
                         'tests/intent_settings_projection/run.py', 'tests/intent_settings_projection/allocation.rs',
                         'tests/intent_settings_projection/test_run.py', 'tests/intent_settings_projection/README.md'):
            hashes[relative] = hashlib.sha256((root / relative).read_bytes()).hexdigest()
        (evidence / f'{args.label}-source-hashes.json').write_text(json.dumps(hashes, indent=2) + '\n')
        (evidence / f'{args.label}-extracted.rs').write_text(source)
        with (evidence / f'{args.label}.log').open('w') as log:
            log.write('CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 DEV_DEBUG=0 TEST_DEBUG=0 cargo ' + ' '.join(cargo_args) + '\n')
            log.flush()
            result = subprocess.run(['cargo'] + cargo_args, cwd=root if args.root else workspace,
                                    env=env, stdout=log, stderr=subprocess.STDOUT)
        (evidence / f'{args.label}.exit').write_text(str(result.returncode) + '\n')
        print((evidence / f'{args.label}.log').read_text(), end='')
        raise SystemExit(result.returncode)


if __name__ == '__main__':
    main()
