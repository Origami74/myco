# Session metadata snapshots

`myco-napplet-runtime/tests/session_snapshot.rs` is an ordinary Cargo integration
test using the actual runtime `Session`, not extracted code or a surrogate.

## Reproduce

From the checkout root with Python 3.11+, a complete Rust toolchain, linker,
and the project's dependency cache available:

```sh
python3 tests/session_snapshot/run.py --evidence /absolute/fresh/evidence \
  --label red --target /absolute/shared/target -- \
  test --offline -p myco-napplet-runtime --test session_snapshot \
  populated_session_clone_allocates_nothing -- --exact --nocapture
python3 tests/session_snapshot/run.py --evidence /absolute/fresh/evidence \
  --label suite --target /absolute/shared/target -- \
  test --offline -p myco-napplet-runtime
python3 tests/session_snapshot/run.py --evidence /absolute/fresh/evidence \
  --label clippy --target /absolute/shared/target -- \
  clippy --offline -p myco-napplet-runtime --all-targets -- -D warnings
python3 tests/session_snapshot/run.py --evidence /absolute/fresh/evidence \
  --label root-blocker --root --target /absolute/shared/target -- \
  test --offline --workspace
```

Run the first command against pre-optimization production to reproduce RED.
Labels must be fresh: existing copied workspaces are never overwritten.
The runner follows `tests/neighbor_read_dedup/run.py`'s reduced-workspace method:
byte-copy this checkout's complete `myco-napplet-runtime` and `nsite-deck`, change
only copied root workspace membership, retain the original lockfile, and verify
resolved external name/version/source/checksum identities against that lock.
It records source SHA-256s, commands, exits, and memory/disk/process state.
No runtime dependencies are stubbed (not even http-tunnel is needed here).

Every Cargo invocation, including Cargo's rustc children, holds the global
`/var/lib/hermes/workspace/.myco-heavy-build.lock` exclusively. Resource checks
run under the same lock before Cargo. The runner sets `CARGO_BUILD_JOBS=1`,
`CARGO_INCREMENTAL=0`, `CARGO_PROFILE_DEV_DEBUG=0`, and
`CARGO_PROFILE_TEST_DEBUG=0`; no additional memory/time limit is imposed.

## Scope and recorded evidence

Evidence: `/var/lib/hermes/workspace/session-metadata-evidence-20261129`.

- `red.log` / `red.exit`: before production changes, the clone allocation test
  fails with **84 allocations**, expected **0**, exit 101.
- `green.log` / `green.exit`: after the minimal four-field Arc/COW change,
  all four snapshot tests pass, including the **zero-allocation clone**, exit 0.
- `suite.log` / `suite.exit`: final formatted source: 316 runtime unit tests,
  42 integration tests (including the four new ones), zero doc tests; exit 0.
- `clippy.log` / `clippy.exit`: final narrowed runtime all-targets Clippy with
  `-D warnings`, exit 0.
- `root-blocker.log` / `root-blocker.exit`: full workspace test attempt fails
  loading absent `reference/fips/Cargo.toml`, exit 101. This is **not** a full
  workspace, mobile, or device build verification.

The allocator delegates to `System` and counts alloc/alloc_zeroed/realloc on
only the current test thread. Setup, assertion formatting and snapshot drop
are outside the measured interval. `black_box` keeps the actual clone live.
The fixture populates all three identity strings, three grants, three explicit
implemented domains, all **64** INC topics, and one relay subscription/filter.
It asserts exactly **zero allocations for one Session clone**, not zero total
work, zero atomic operations, zero construction allocations, or elapsed speed.

Semantic checks cover grant replacement in both directions and old/new views,
mandatory shell support, runtime supports independent of grants, unknown domains,
pre-handshake delivery refusal, topic insertion/removal isolation in both
directions, duplicate/unknown operations and the **64-topic** limit, revoke-time
INC delivery gating, the **64-subscription** limit, and existing generation vs.
subscription-owner cancellation lifetimes while snapshots remain alive.

This targets allocations during capability-call snapshots, not timer wakeups.
It makes no idle-battery, end-to-end latency, mobile memory, or energy claim.
Metadata construction adds Arc allocations; mutating shared topics copies the
set, and old metadata remains alive until its last snapshot is dropped.
Full repository CI remains required before merge.
