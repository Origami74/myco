"""Portable runner regression test; no real Rust compiler or build is executed."""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


class RunnerTest(unittest.TestCase):
    def test_default_compiler_uses_caller_path_under_heavy_lock(self):
        runner = Path(__file__).with_name("run.sh")
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            suite = base / "repo" / "tests" / "intent_expiry"
            suite.mkdir(parents=True)
            shutil.copyfile(runner, suite / "run.sh")
            (suite / "harness.rs").touch()
            tools = base / "bin"
            tools.mkdir()
            for name in ("dirname", "flock", "free", "ps", "mktemp", "rm"):
                executable = shutil.which(name)
                if executable is None:
                    self.fail(f"Required runner utility missing: {name}")
                (tools / name).symlink_to(executable)
            fake = tools / "rustc"
            # Both fake stages probe the lock independently and record their environment.
            probe = '''import errno, fcntl, json, os, sys
from pathlib import Path
with open(os.environ["TEST_LOCK"], "a") as lock:
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as error:
        if error.errno not in (errno.EAGAIN, errno.EACCES):
            raise
        held = True
    else:
        held = False
with open(os.environ["TEST_LOG"], "a") as log:
    log.write(json.dumps({"stage": STAGE, "args": sys.argv[1:],
                          "lock_held": held,
                          "jobs": os.environ.get("CARGO_BUILD_JOBS"),
                          "path": os.environ["PATH"]}) + "\\n")
'''
            binary = "#!" + sys.executable + "\nSTAGE = 'binary'\n" + probe
            fake.write_text(
                "#!" + sys.executable + "\nSTAGE = 'compiler'\n" + probe
                + "output = Path(sys.argv[sys.argv.index('-o') + 1])\n"
                + "output.write_text(" + repr(binary) + ")\n"
                + "output.chmod(0o755)\n"
            )
            fake.chmod(0o755)
            # A regression must fail safely, never run an absolute real compiler.
            guard = base / "guard.sh"
            guard.write_text('''guard_compiler() {
    if [[ ${rustc-} == /* && ${rustc-} != "$TEST_FAKE_RUSTC" ]]; then
        printf '%s\\n' "blocked non-PATH compiler: $rustc" >&2
        exit 97
    fi
}
trap guard_compiler DEBUG
''')
            log = base / "invocations.jsonl"
            env = {
                "PATH": str(tools), "HOME": str(base), "LC_ALL": "C",
                "TMPDIR": str(base), "BASH_ENV": str(guard),
                "TEST_FAKE_RUSTC": str(fake), "TEST_LOG": str(log),
                "TEST_LOCK": str(base / ".myco-heavy-build.lock"),
                "CARGO_BUILD_JOBS": "99",
            }
            bash = shutil.which("bash")
            if bash is None:
                self.fail("Required runner utility missing: bash")
            result = subprocess.run(
                [bash, str(suite / "run.sh"), "--nocapture"],
                env=env, capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            records = [json.loads(line) for line in log.read_text().splitlines()]
            self.assertEqual([record["stage"] for record in records], ["compiler", "binary"])
            self.assertEqual(records[0]["args"][:3],
                             ["--edition=2021", "--test", str(suite / "harness.rs")])
            self.assertEqual(records[1]["args"], ["--nocapture"])
            for record in records:
                self.assertTrue(record["lock_held"], record)
                self.assertEqual(record["jobs"], "1")
                self.assertEqual(record["path"], str(tools))


if __name__ == "__main__":
    unittest.main()
