# Intent settings projection regression harness

This harness compiles verbatim source slices for `archetype_views`, the former
catalog path (`catalog_from`, `builtin_handlers`, `handler_key`,
`napplet_address`), and the actual Library types. It depends on exact copies of
`myco-napplet-runtime` and `nsite-deck`, not stand-ins. The new differential tests
are extracted verbatim from `myco-core/src/intent/tests.rs`. No tested intent
behavior is stubbed. The rest of `myco-core`, including its host tests, is not
compiled: the root workspace needs the local `reference/fips` dependency.

The allocator regression is deliberately confined to this harness so the
application's global allocator is unaffected. It measures allocations on only
the calling test thread, only during projection, with all input construction
outside the measurement. Two inputs have identical display fields and roles but
vastly different conventions and parameter metadata. Their output and allocation
byte counts must match. The test checks an invariant, not a timing threshold.
The unsafe allocator implementation delegates allocation, reallocation and
freeing unchanged to Rust's `System` allocator and only records requested sizes.

Run with Python 3, Cargo/Rust and a working C linker on `PATH`:

```sh
python3 tests/intent_settings_projection/run.py \
  --evidence /var/lib/hermes/workspace/intent-settings-projection-evidence-20261129 \
  --label focused -- test --offline -p settings-projection -- --nocapture
python3 tests/intent_settings_projection/run.py \
  --evidence /var/lib/hermes/workspace/intent-settings-projection-evidence-20261129 \
  --label full-tests -- test --offline --workspace -- --nocapture
python3 tests/intent_settings_projection/run.py \
  --evidence /var/lib/hermes/workspace/intent-settings-projection-evidence-20261129 \
  --label clippy -- clippy --offline --workspace --all-targets -- -D warnings
```

`--root` runs Cargo in the original isolated worktree, to record actual root
workspace blockers. Every Cargo invocation holds the shared heavy-build flock,
uses one build job, disables incremental compilation and dev/test debug info,
and reuses `/var/lib/hermes/workspace/resource-check-evidence-20261128/target`.
Memory, processes and disk are captured after acquiring the lock and before each
invocation. The evidence directory retains complete logs, exit statuses,
SHA-256 source manifests, generated Rust source and the narrowed workspace.
Labels overwrite earlier evidence: use a fresh label to retain a distinct run.

The harness rejects missing/duplicate differential markers and missing, duplicate,
or non-`#[test]` expected differential test functions before invoking Cargo.
`python3 -m unittest discover -s tests/intent_settings_projection -v` exercises
these fail-closed cases and destination-only dependency source removal without
starting Cargo. Dependency sources are mirrored exactly (including removals),
while `target` directories are preserved. Allocator callbacks use saturating
counters and fallible TLS access; an unwind guard disables measurement on panic.

Portability: Python 3 is selected by the caller, not vendored. The retained
verification recipe uses the available Nix Python path
`/nix/store/1wbgna3xlprfllr1ysgpy9xiz0rxzglz-python3-3.12.15/bin/python3`;
substitute your Python 3 executable elsewhere. The shared target path above is
intentionally machine-specific for cache reuse, not a portable default; adjust
it in `run.py` on another host. No targets need deleting.

This is not full FIPS, Android, JNI, WebView or physical-device validation, and
allocation bytes are not a latency or battery measurement. The differential
oracle intentionally retains the old projection: changes to settings semantics
must update the compatibility expectation explicitly.
