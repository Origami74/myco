# Nearby filtered link snapshot regression

This standalone crate compiles the **entire current** `neighbor/link.rs`
(including its unit tests) and `neighbor/id.rs`. The build script appends
only the child regression test module to access private store fields.
It extracts the actual `Reach` enum from `nearby.rs`, with a fail-closed
signature check, rather than building the transport/runtime. No accessor
algorithm or offer type is copied or mocked.

Run from the repository root (a Rust toolchain and C linker are required):

```sh
free -m
ps -C cargo,rustc,cc1 -o pid,comm
CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 \
  flock /var/lib/hermes/workspace/.myco-heavy-build.lock \
  cargo test --offline --manifest-path myco-core/tests/nearby-filtered-links/Cargo.toml -- --nocapture
```

Keep the standalone lockfile: the pinned nostr version used by the prior
link-key harness is yanked and cannot be freshly resolved offline.

The thread-local test allocator counts calls and requested bytes only
inside each accessor invocation. Fixture creation, signing, assertions and
printing are outside measurement. Both alloc/realloc and alloc_zeroed are
counted. Measurements are deterministic allocation regressions, not timing
benchmarks: scanning still scales with link count, but unrelated offer
payloads must not be cloned. Tests also check first-match behavior,
ordering, owned snapshots, and mutex release.

This does not replace full-workspace or Android/device validation. The
workspace cannot resolve its missing `reference/fips` path dependency in
this checkout; no transport behavior is exercised here.
