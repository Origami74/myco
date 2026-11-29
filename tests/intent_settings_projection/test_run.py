"""Fast fail-closed harness regressions; no Cargo processes are started."""
import importlib.util
from pathlib import Path
import shutil
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).with_name('run.py')
ROOT = SCRIPT.resolve().parents[2]
MARKER = '// Settings projection differential coverage.'
EXPECTED = (
    'settings_projection_matches_catalog_for_titles_pointers_authors_and_defaults',
    'settings_projection_matches_catalog_for_missing_roles_kinds_and_library_order',
    'settings_projection_keeps_distinct_entries_but_deduplicates_each_entries_roles',
)
spec = importlib.util.spec_from_file_location('projection_run', SCRIPT)
assert spec is not None and spec.loader is not None
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


class HarnessTests(unittest.TestCase):
    def invoke(self, tests):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / 'root'
            for relative in ('Cargo.toml', 'Cargo.lock', 'myco-core/src/intent.rs',
                             'myco-core/src/content.rs',
                             'tests/intent_settings_projection/allocation.rs',
                             'tests/intent_settings_projection/run.py'):
                destination = root / relative
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / relative, destination)
            for crate in ('nsite-deck', 'myco-napplet-runtime'):
                (root / crate).mkdir()
            (root / 'myco-core/src/intent/tests.rs').parent.mkdir(exist_ok=True)
            (root / 'myco-core/src/intent/tests.rs').write_text(tests)
            with patch.object(runner, '__file__', str(root / 'tests/intent_settings_projection/run.py')), \
                 patch.object(sys, 'argv', ['run.py', '--evidence', str(Path(temp) / 'evidence'),
                                           '--label', 'regression', '--', 'test']), \
                 patch.object(runner.subprocess, 'run') as run:
                try:
                    runner.main()
                finally:
                    self.assertFalse(any(call.args[0][0] == 'cargo' for call in run.call_args_list),
                                     'invalid coverage reached Cargo')

    def test_missing_marker_rejected_before_cargo(self):
        tests = (ROOT / 'myco-core/src/intent/tests.rs').read_text().replace(MARKER, '')
        with self.assertRaisesRegex(ValueError, 'marker'):
            self.invoke(tests)


    def test_dependency_sync_removes_destination_only_source(self):
        with tempfile.TemporaryDirectory() as temp:
            source, destination = Path(temp) / 'source', Path(temp) / 'destination'
            source.mkdir()
            (source / 'lib.rs').write_text('current')
            destination.mkdir()
            (destination / 'stale.rs').write_text('must disappear')
            runner.sync_dependency(source, destination)
            self.assertEqual({p.name for p in destination.iterdir()}, {'lib.rs'})
            self.assertEqual((destination / 'lib.rs').read_text(), 'current')

    def test_duplicate_expected_test_rejected_before_cargo(self):
        tests = (ROOT / 'myco-core/src/intent/tests.rs').read_text()
        tests += '\n#[test]\nfn ' + EXPECTED[0] + '() {}\n'
        with self.assertRaisesRegex(ValueError, EXPECTED[0]):
            self.invoke(tests)

    def test_dependency_sync_preserves_build_targets(self):
        with tempfile.TemporaryDirectory() as temp:
            source, destination = Path(temp) / 'source', Path(temp) / 'destination'
            source.mkdir()
            (source / 'target').mkdir()
            (source / 'target/ignored').write_text('not source')
            (destination / 'target').mkdir(parents=True)
            (destination / 'target/cached').write_text('retain')
            (destination / 'src').mkdir()
            (destination / 'src/stale.rs').write_text('remove')
            runner.sync_dependency(source, destination)
            self.assertFalse((destination / 'src').exists())
            self.assertEqual({p.name for p in (destination / 'target').iterdir()}, {'cached'})

    def test_duplicate_marker_rejected_before_cargo(self):
        tests = (ROOT / 'myco-core/src/intent/tests.rs').read_text() + '\n' + MARKER
        with self.assertRaisesRegex(ValueError, 'marker'):
            self.invoke(tests)

    def test_each_missing_expected_test_rejected_before_cargo(self):
        for name in EXPECTED:
            with self.subTest(name=name):
                tests = (ROOT / 'myco-core/src/intent/tests.rs').read_text().replace(name, 'renamed_test')
                with self.assertRaisesRegex(ValueError, name):
                    self.invoke(tests)

    def test_missing_test_attribute_rejected_before_cargo(self):
        tests = (ROOT / 'myco-core/src/intent/tests.rs').read_text().replace(
            '#[test]\nfn ' + EXPECTED[0], 'fn ' + EXPECTED[0])
        with self.assertRaisesRegex(ValueError, EXPECTED[0]):
            self.invoke(tests)


if __name__ == '__main__':
    unittest.main()
