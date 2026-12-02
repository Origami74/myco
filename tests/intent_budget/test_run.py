"""Runner safety tests with a fake cargo test double; no Rust builds or build evidence."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


class RunnerSnapshotTest(unittest.TestCase):
    def test_stale_workspace_cannot_contaminate_cargo_cwd(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            root = base / "checkout"
            runner = root / "tests" / "intent_budget" / "run.py"
            runner.parent.mkdir(parents=True)
            shutil.copyfile(Path(__file__).with_name("run.py"), runner)
            for crate in ("nsite-deck", "myco-napplet-runtime"):
                (root / crate).mkdir()
                (root / crate / "current.rs").write_text("// current source\n")
            (root / "Cargo.toml").write_text('[workspace]\nmembers = ["unused"]\n')
            (root / "Cargo.lock").write_text("# runner test fixture only\n")
            evidence = base / "evidence"
            stale = evidence / "workspace" / "myco-napplet-runtime" / "stale.rs"
            stale.parent.mkdir(parents=True)
            stale.write_text("// stale source must be preserved, never executed\n")
            old_record = evidence / "old.log"
            old_record.write_text("previous evidence\n")
            bin_dir = base / "bin"
            bin_dir.mkdir()
            cargo = bin_dir / "cargo"
            cargo.write_text(
                f"#!{sys.executable}\n"
                "# Fake cargo: runner safety test double, NOT build evidence.\n"
                "import json, os\n"
                "from pathlib import Path\n"
                "print(json.dumps({'test_double': 'fake cargo; no build',\n"
                " 'cwd': os.getcwd(),\n"
                " 'stale': Path('myco-napplet-runtime/stale.rs').exists(),\n"
                " 'current': Path('myco-napplet-runtime/current.rs').read_text()}))\n"
            )
            cargo.chmod(0o755)
            env = os.environ.copy()
            env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
            snapshots = []
            for label in ("first", "second"):
                result = subprocess.run(
                    [sys.executable, str(runner), "--evidence", str(evidence),
                     "--label", label, "--", "test"],
                    env=env, capture_output=True, text=True, timeout=30,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                log = (evidence / f"{label}.log").read_text()
                observed = json.loads(log.splitlines()[-1])
                self.assertFalse(observed["stale"], "stale evidence/workspace source reached cargo cwd")
                self.assertEqual(observed["current"], "// current source\n")
                snapshot = Path(observed["cwd"])
                self.assertEqual(snapshot.parent, evidence)
                self.assertFalse(snapshot.exists(), "temporary source snapshot was not cleaned up")
                snapshots.append(snapshot)
                self.assertEqual((evidence / f"{label}.exit").read_text(), "0\n")
                hashes = json.loads((evidence / f"{label}-source-hashes.json").read_text())
                self.assertEqual(set(hashes), {"nsite-deck/current.rs", "myco-napplet-runtime/current.rs"})
                self.assertTrue((evidence / f"{label}-resources.log").is_file())
            self.assertNotEqual(*snapshots)
            self.assertEqual(stale.read_text(), "// stale source must be preserved, never executed\n")
            self.assertEqual(old_record.read_text(), "previous evidence\n")
            self.assertTrue((evidence / "first.log").is_file())


if __name__ == "__main__":
    unittest.main()
