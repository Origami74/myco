#!/usr/bin/env python3
"""Build the actual runtime in a two-crate workspace, without resolving FIPS."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--label", required=True)
    parser.add_argument("--target", type=Path)
    parser.add_argument("cargo_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.update(CARGO_BUILD_JOBS="1", CARGO_INCREMENTAL="0",
               CARGO_PROFILE_DEV_DEBUG="0", CARGO_PROFILE_TEST_DEBUG="0")
    env["CARGO_TARGET_DIR"] = str((args.target or evidence / "target").resolve())
    cargo_args = args.cargo_args[1:] if args.cargo_args[:1] == ["--"] else args.cargo_args
    command = ["cargo"] + cargo_args
    lock = root.parent / ".myco-heavy-build.lock"
    with lock.open("a") as guard, tempfile.TemporaryDirectory(
            dir=evidence, prefix="workspace-") as snapshot:
        fcntl.flock(guard, fcntl.LOCK_EX)
        with (evidence / f"{args.label}-resources.log").open("w") as log:
            for check in (["date", "-u"], ["free", "-m"],
                          ["df", "-h", str(evidence)],
                          ["ps", "-eo", "pid,comm,rss,args", "--sort=-rss"]):
                subprocess.run(check, stdout=log, stderr=subprocess.STDOUT, check=True)
        workspace = Path(snapshot)
        hashes = {}
        for crate in ("nsite-deck", "myco-napplet-runtime"):
            shutil.copytree(root / crate, workspace / crate,
                            ignore=shutil.ignore_patterns("target"))
            for source in (root / crate).rglob("*"):
                if source.is_file() and "target" not in source.parts:
                    relative = source.relative_to(root)
                    assert source.read_bytes() == (workspace / relative).read_bytes()
                    hashes[str(relative)] = hashlib.sha256(source.read_bytes()).hexdigest()
                    if source.suffix == ".rs":
                        (workspace / relative).touch()
        manifest = (root / "Cargo.toml").read_text()
        start = manifest.index("members = [")
        end = manifest.index("]", start) + 1
        (workspace / "Cargo.toml").write_text(
            manifest[:start] + 'members = ["nsite-deck", "myco-napplet-runtime"]' + manifest[end:])
        shutil.copyfile(root / "Cargo.lock", workspace / "Cargo.lock")
        (evidence / f"{args.label}-source-hashes.json").write_text(
            json.dumps(hashes, indent=2) + "\n")
        with (evidence / f"{args.label}.log").open("w") as log:
            log.write("CARGO_BUILD_JOBS=1 " + " ".join(command) + "\n")
            log.flush()
            result = subprocess.run(command, cwd=workspace, env=env,
                                    stdout=log, stderr=subprocess.STDOUT)
        (evidence / f"{args.label}.exit").write_text(str(result.returncode) + "\n")
        print((evidence / f"{args.label}.log").read_text(), end="")
        raise SystemExit(result.returncode)


if __name__ == "__main__":
    main()
