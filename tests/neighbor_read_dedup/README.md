# Neighborhood read admission regression

The semantic tests are ordinary Cargo integration tests:

```sh
cargo test -p myco-napplet-runtime --test neighbor_read_dedup
```

From the repository root, with Python 3.11+, a complete Rust toolchain (including
`std`), a C linker, and the project's Cargo cache available:

```sh
python3 tests/neighbor_read_dedup/run.py --evidence /absolute/path/to/evidence --label budget
python3 tests/neighbor_read_dedup/run.py --evidence /absolute/path/to/evidence/runtime \
  --label runtime --mode runtime --target /absolute/path/to/shared-target \
  -- test --offline -p myco-napplet-runtime
```

The runner serializes Rust/Cargo work through
`/var/lib/hermes/workspace/.myco-heavy-build.lock`, records processes/memory/disk,
and sets `CARGO_BUILD_JOBS=1` for every Cargo invocation. Evidence and target
must be outside the checkout. Use distinct evidence directories for baseline
and optimized runtime runs: a reduced workspace is created once and not overwritten.

## What is measured

`budget.rs` is an **algorithmic surrogate, not backend integration**. The runner
extracts the exact `pub async fn read` body with unique, fail-closed neighboring
anchors. ID `PartialEq` and `Hash` count operations; held events are immediately
ready, permission succeeds, and filtering is pass-through. A fixed standard
hasher makes inputs and counts reproducible; production uses the normal randomized
`HashSet`. Each case supplies two addresses of 10,000 events: either 10,000 unique
IDs repeated across addresses, or 100 distinct IDs repeated within/across them.
The budget is 100 ID operations per input, including rehashes; it is not elapsed
time. Output IDs and first-seen order are also checked. The baseline fails the
first case before reaching the duplicate-heavy case.

`myco-napplet-runtime/tests/neighbor_read_dedup.rs` calls the **actual runtime
route** with actual `nostr` events, filters, sessions and grant checks, and a
scripted `NeighborHost`. Five tests cover duplicates within/across addresses,
first occurrence payload/order, filter OR behavior, a rejected occurrence not
suppressing a later matching same-ID occurrence, no-grant (even with no
addresses), empty inputs/results, repeated addresses, and late
NotFound/Denied/Unsupported errors without partial success. The host's
`subscribe` method panics, asserting reads do not open follows. The deliberately
inconsistent same-ID payload fixtures probe route admission, not signature
verification; cryptographic validation is not this route's job.

## Full crate tests without unrelated platform workspace members

The runner copies **this checkout's** `myco-napplet-runtime` and `nsite-deck`
byte-for-byte (excluding build artifacts), including all existing tests and the
new normal Cargo integration test, and records SHA-256 provenance. It changes
only the copied root manifest's workspace members and copies the root lockfile.
No production modules are extracted or replaced in this mode. It checks resolved
registry/git dependency name/version/source/checksum identities against the
project lockfile after Cargo's reduced-workspace resolution (Cargo can prune
irrelevant lock entries). No alternate candidate's production is used.

Gaps: this does not build other workspace/platform crates, mobile applications,
FIPS reference members, or device neighborhood storage/mesh transports. It is
not a network, device, battery, allocation, or end-to-end backend benchmark.
Hash sets provide expected linear admission with extra memory proportional to
distinct admitted IDs, not a worst-case collision bound. No battery improvement
is quantified. Normal repository-wide CI remains necessary before merge.

## Recorded strict TDD evidence (2026-11-29)

Absolute evidence directory:
`/var/lib/hermes/workspace/neighbor-read-dedup-evidence-20261129`.

- `red.log` / `red.exit`: exact baseline read fails the operation assertion
  (100,000,000 equality operations; 0 hashes; budget 2,000,000), exit 101.
- `baseline/semantics.log`: five real-runtime semantics tests pass before the
  production edit.
- `green.log`: both budget workloads pass after the local-set edit.
- `final-runtime/full.log`: full runtime suite: 316 unit tests, 43 integration
  tests (including these five), zero doc tests; no failures.
- Original `verification.json` preserves baseline hash equality and copied-crate
  provenance. The semantics test was subsequently moved unchanged into the normal
  Cargo test directory; `post-move` evidence covers the final layout.

Initial toolchain attempts are retained (`red-budget*`, `baseline-runtime`):
the split Nix rustc lacked its std sysroot and then a C linker was missing from
PATH. Successful runs used the complete `rust-default-1.98.1` toolchain and the
Nix GCC/binutils wrappers; these setup failures are not the behavioral RED.
The existing resource-check target was reused to stay within disk/memory limits.
