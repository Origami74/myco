# Neighborhood prune batching regression

From the repository root, with Python 3.11+, Cargo/Rust including a linker,
and cached `hex` 0.4.3:

```sh
python3 tests/prune_batch/run.py --evidence /absolute/path/outside/checkout --label focused
python3 tests/prune_batch/run.py --evidence /absolute/path/outside/checkout --label clippy --clippy
```

The runner takes `/var/lib/hermes/workspace/.myco-heavy-build.lock` before
Cargo work and always sets `CARGO_BUILD_JOBS=1`. It records resource snapshots,
source SHA-256 hashes, extracted source, logs and exit codes outside the tree.
It creates a tiny isolated Cargo workspace requiring only the project's existing
`hex` version, not the unavailable `reference/fips` checkout.

The tests exercise **exact source**, not a reimplementation of the algorithm:
on the baseline, the original keep-set expression is extracted byte-for-byte
and its `table.keys.iter()` is observed through a counting wrapper. With the
optimization, the exact `event_prune_keeps` helper is extracted and supplied
an iterator with `inspect` to count row visits. A source assertion checks its
call site remains connected to `prune_now`. `is_blob` is also extracted.
`hex` is the real cached crate. The ID wrapper has the same 32-byte shape and
standard equality/order/hash derives; unused `Held` values are represented by
`()`. This is a focused algorithm harness, **not a myco-core compilation or
backend integration test**. It does not execute the async write gate, table
mutex, retain calls or orphan-blob deletion; those remain unchanged by the diff.

Three tests cover a 256-key/32-neighborhood scan budget, empty queued sets,
and exact keep-set semantics for shared/unqueued memberships, queued
neighborhoods with no valid events, invalid hex/lengths, uppercase hex and blobs.
An empty queue must not consume the iterator (including blob-only pruning).
The desired work is one global key scan plus membership traversal and expected
constant-time queued-set lookup, rather than queued-neighborhoods × global keys.
Keep-set memory remains proportional to retained memberships plus queued sets;
no timing, battery or worst-case hash-collision improvement is claimed.

## Recorded strict TDD

Evidence: `/var/lib/hermes/workspace/prune-batch-evidence-20261129`.
The tests and runner were written before the production edit. `red.log` shows
8,192 visits versus a budget of 256 (exit 101), while the two semantic cases
already passed. `green.log` shows 256 visits and all three tests passing.
`final-green.log` and `final-clippy.log` cover the final formatted source.
Full workspace build, core tests and clippy require the missing
`reference/fips/Cargo.toml`; their actual failures are saved separately.
Workspace `cargo fmt --all --check` and focused rustfmt both pass. No Android,
device, backend/concurrency, full workspace test or full myco-core clippy
success is claimed.
