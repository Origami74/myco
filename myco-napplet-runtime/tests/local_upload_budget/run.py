#!/usr/bin/env python3
"""Compile exact std-only quota source and tests, without the FIPS workspace.

Usage: python run.py EVIDENCE_DIR [TEST_FILTER]
Caller must hold .myco-heavy-build.lock; this runner launches one rustc.
This is focused source verification, not full runtime integration validation.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

root = Path(__file__).resolve().parents[2]
out = Path(sys.argv[1]).resolve()
out.mkdir(parents=True, exist_ok=True)
source = root / 'src/nap/upload.rs'
identity = root / 'src/session.rs'
tests = root / 'src/nap/upload_budget_tests.rs'
upload = source.read_text()
session = identity.read_text()
start = session.index('#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]\npub struct NappletIdentity')
end = session.index('    pub fn with_author', start)
identity_code = session[start:end] + '}\n'
start = upload.index('#[derive(Default)]\npub struct LocalUploads')
end = upload.index('// The spec\'s error strings', start)
quota_code = upload[start:end]
max_line = next(line for line in upload.splitlines() if line.startswith('pub const MAX_BYTES:'))
constants = '\n'.join(line for line in upload.splitlines() if line.startswith(('pub const LOCAL_BUDGET_BYTES:', 'const LOCAL_WINDOW:')))
code = ('use std::collections::{HashMap, VecDeque};\nuse std::sync::Mutex;\n'
        'use std::time::{Duration, Instant};\n' + max_line + '\n' + constants + '\n'
        + identity_code + quota_code + '\n#[cfg(test)] mod budget_tests {\n' + tests.read_text() + '\n}\n')
(out / 'harness.rs').write_text(code)
(out / 'source-hashes.json').write_text(json.dumps({str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest() for p in (source, identity, tests)}, indent=2))
env = dict(os.environ, CARGO_BUILD_JOBS='1')
subprocess.run(['rustc', '--edition=2021', '--test', '-D', 'warnings', str(out / 'harness.rs'), '-o', str(out / 'quota-tests')], check=True, env=env)
result = subprocess.run([str(out / 'quota-tests'), *sys.argv[2:], '--nocapture'], env=env)
sys.exit(result.returncode)
