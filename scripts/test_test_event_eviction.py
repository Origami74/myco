#!/usr/bin/env python3
"""Runner path regressions; run with python3 scripts/test_test_event_eviction.py.

Only the compiler/test subprocess boundary is mocked: source extraction and
provenance checks run normally. No Rust compilation or global build lock.
"""
import contextlib
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name('test-event-eviction.py')
spec = importlib.util.spec_from_file_location('event_eviction_runner', SCRIPT)
assert spec is not None and spec.loader is not None
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


class OutputPathTests(unittest.TestCase):
    def check_output_path(self, output):
        # check_output itself calls subprocess.run; capture the real pinned
        # source before mocking that shared boundary.
        baseline = subprocess.check_output(
            [os.environ.get('GIT', 'git'), 'show', f'{runner.BASE}:{runner.SOURCE}'],
            cwd=runner.ROOT, text=True)
        with tempfile.TemporaryDirectory(prefix='myco-runner-test-') as tmp:
            cwd = Path.cwd()
            try:
                os.chdir(tmp)
                expected = (Path(tmp) / output).resolve()
                with patch.object(sys, 'argv', [str(SCRIPT), '--output', output]), \
                     patch.dict(os.environ, {'MYCO_BUILD_LOCK': str(Path(tmp) / 'build.lock')}), \
                     patch.object(subprocess, 'check_output', return_value=baseline), \
                     patch.object(subprocess, 'run', return_value=subprocess.CompletedProcess([], 0)) as run, \
                     contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(runner.main(), 0)
                self.assertEqual(run.call_count, 2)
                compile_args = run.call_args_list[0].args[0]
                execute_args = run.call_args_list[1].args[0]
                # An absolute executable cannot accidentally search PATH.
                self.assertEqual(execute_args, [str(expected / 'event-eviction'),
                                                '--test-threads=1', '--nocapture'])
                self.assertEqual(compile_args[3], str(expected / 'event-eviction.rs'))
                self.assertEqual(compile_args[4:], ['-o', str(expected / 'event-eviction')])
                self.assertTrue((expected / 'event-eviction.rs').is_file())
            finally:
                os.chdir(cwd)

    def test_dot_output_executes_absolute_local_binary(self):
        self.check_output_path('.')

    def test_relative_output_executes_absolute_local_binary(self):
        self.check_output_path('relative/artifacts')


if __name__ == '__main__':
    unittest.main()
