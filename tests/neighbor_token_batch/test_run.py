"""Lightweight real-CLI regressions; never invokes the real Cargo executable."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest


SCRIPT = Path(__file__).with_name('run.py')


class RunnerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.root = self.base / 'repo'
        self.script = self.root / 'tests/neighbor_token_batch/run.py'
        self.script.parent.mkdir(parents=True)
        shutil.copyfile(SCRIPT, self.script)
        (self.root / 'Cargo.toml').write_text('[workspace]\nmembers = []\n')
        (self.root / 'Cargo.lock').write_text('version = 3\npackage = []\n')
        for crate in ('myco-napplet-runtime', 'nsite-deck'):
            (self.root / crate).mkdir()
            (self.root / crate / 'Cargo.toml').write_text('fixture\n')
        source = self.root / 'myco-core/src/neighbor'
        source.mkdir(parents=True)
        for name in ('host', 'store', 'id'):
            (source / (name + '.rs')).write_text('// fixture\n')
        (self.script.parent / 'seams.rs').write_text('// fixture\n')
        binaries = self.base / 'bin'
        binaries.mkdir()
        cargo = binaries / 'cargo'
        cargo.write_text('#!/bin/sh\nprintf "fake cargo only\\n"\nexit 0\n')
        cargo.chmod(0o755)
        self.env = dict(os.environ, PATH=str(binaries) + os.pathsep + os.environ.get('PATH', ''))
        self.evidence = self.base / 'evidence'

    def command(self, label):
        return [sys.executable, str(self.script), '--evidence', str(self.evidence), '--label=' + label]

    def test_rejects_unsafe_labels_before_any_evidence_writes(self):
        victim = self.base / 'victim.log'
        victim.write_text('do not overwrite\n')
        for label in ('', '.', '..', '../victim', 'nested/name', str(self.base / 'victim')):
            with self.subTest(label=label):
                result = subprocess.run(self.command(label), env=self.env, capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn('--label', result.stderr)
                self.assertFalse(self.evidence.exists(), 'invalid label created evidence')
                self.assertEqual(victim.read_text(), 'do not overwrite\n')

    def test_workspace_untouched_until_heavy_lock_is_released(self):
        for existing in (False, True):
            with self.subTest(existing=existing):
                if self.evidence.exists():
                    shutil.rmtree(self.evidence)
                if existing:
                    workspace = self.evidence / 'workspace'
                    workspace.mkdir(parents=True)
                    (workspace / 'Cargo.lock').write_text('existing lockfile sentinel\n')
                    source = workspace / 'myco-napplet-runtime/Cargo.toml'
                    source.parent.mkdir()
                    source.write_text('existing source sentinel\n')
                def snapshot():
                    return {str(p.relative_to(self.evidence)): p.read_bytes()
                            for p in self.evidence.rglob('*') if p.is_file()}
                before = snapshot()
                holder_code = (
                    'import fcntl, sys; '
                    'f = open(sys.argv[1], "a"); '
                    'fcntl.flock(f, fcntl.LOCK_EX); '
                    'print("locked", flush=True); sys.stdin.read()'
                )
                with subprocess.Popen(
                    [sys.executable, '-c', holder_code, str(self.base / '.myco-heavy-build.lock')],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                ) as holder:
                    self.assertEqual(holder.stdout.readline().strip(), 'locked')
                    runner = subprocess.Popen(self.command('safe-label'), env=self.env,
                                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                    try:
                        deadline = time.monotonic() + 10
                        while time.monotonic() < deadline:
                            if runner.poll() is not None:
                                self.fail('runner exited instead of waiting for the heavy lock')
                            wait_channel = Path(f'/proc/{runner.pid}/wchan').read_text()
                            if 'lock' in wait_channel:
                                break
                            time.sleep(0.01)
                        else:
                            self.fail('runner did not block on the held flock')
                        self.assertEqual(snapshot(), before, 'workspace was written before acquiring lock')
                        if not existing:
                            self.assertFalse(self.evidence.exists(), 'evidence created before acquiring lock')
                    finally:
                        holder.stdin.close()
                        holder.wait(timeout=10)
                        stdout, stderr = runner.communicate(timeout=10)
                    self.assertEqual(runner.returncode, 0, stderr)
                    self.assertIn('fake cargo only', stdout)
                    self.assertEqual((self.evidence / 'safe-label.exit').read_text(), '0\n')
                    self.assertEqual((self.evidence / 'safe-label-resolved.lock').read_bytes(),
                                     (self.root / 'Cargo.lock').read_bytes())


if __name__ == '__main__':
    unittest.main()
