# Intent correlation regression tests

The tests live in `myco-napplet-runtime/src/nap/intent.rs`, alongside the real
private parsers. Each checks original and cloned requests after the input is
dropped. Large ignored fields at both levels must not survive in `call`;
validated payloads, hints, behavior, target values, correlation and all reply
methods must remain unchanged. Cases include missing/empty/Unicode IDs, custom
message types and already-suffixed result types. Launch covers named and root
coordinates.

## Reproduce without FIPS

From the repository root, with Python 3, Cargo, Rust and a native linker on PATH:

```sh
python3 tests/intent_correlation/run.py \
  --evidence /tmp/intent-correlation-evidence --label intent-green \
  -- test --offline -p myco-napplet-runtime --lib nap::intent::tests::
```

Remove `--offline` if dependencies are not cached. `--target /path/to/cached/target`
can reuse a compatible target. The runner holds the workspace parent's
`.myco-heavy-build.lock` for resource checks, copying and the Cargo command,
and always sets `CARGO_BUILD_JOBS=1`, disables incremental builds and debug info.
Do not run another heavy build outside that lock against the shared target.

The harness copies the **complete, unchanged runtime and nsite-deck sources**
into an evidence-local workspace, changing only the root workspace member list
so Cargo does not resolve the unrelated local FIPS checkout. It uses the root
Cargo.lock, records SHA-256 hashes of copied source files, and records resource
checks, exact Cargo output and exit status per label. No parser, envelope,
dispatch or validation algorithm is stubbed or reimplemented.

Other checks use the same runner with distinct labels:

```text
-- test --offline -p myco-napplet-runtime --lib
-- clippy --offline -p myco-napplet-runtime --lib --tests -- -D warnings
-- fmt --all -- --check
```

Historical RED/GREEN evidence for this change is in
`/var/lib/hermes/workspace/intent-correlation-evidence-20261128`:
`invoke-red.log` (expected assertion failure), `invoke-green.log`,
`launch-red.log` (expected assertion failure), `launch-green.log`.
