# CVM discovery payload independence regression

Run from the repository root (Python 3.11+, Rust/Cargo and a C compiler):

```sh
CARGO_BUILD_JOBS=1 python3 tests/cvm_discovery/run.py \
  --evidence /tmp/cvm-discovery-evidence --label green \
  --target /tmp/cvm-discovery-target
```

Use a fresh label for every invocation: evidence is never overwritten. The
runner takes `.myco-heavy-build.lock` in the repository's parent only while
building/testing, records memory/process/disk state before the build, forces
`CARGO_BUILD_JOBS=1`, disables incremental/debug info, and uses offline Cargo.
Dependencies must already be cached (or populate Cargo's cache beforehand).

This is **not a replacement model**: the runner byte-extracts `Found`, its
methods, `tag_value`, `priced`, and `servers_of` from
`myco-napplet-runtime/src/nap/cvm.rs`, and copies the announcement constants.
It compiles those exact definitions with real signed `nostr::Event` fixtures,
nostr 0.44.3 (including the runtime's std/nip44/nip59 features), and serde_json
1.0.150. The original lockfile seeds resolution; external resolved package
versions, sources and checksums must all occur in the repository lockfile.
Snapshots of the full original source, tests, runner and lockfile, their SHA-256
hashes, generated source, resolved lockfile, resource log, test output and exit
status stay in the evidence directory. This is a focused fallback independent
of unrelated workspace path dependencies, not a substitute for runtime tests.

The allocation test compares four capability announcements, kinds 11317–11320,
with `{}` versus 81,821 bytes of rich valid JSON **per event**. Signing, fixture
construction, sorting the unordered capability set, assertions and output
serialization are outside measurement. A thread-local counter records allocation
calls and requested bytes (including reallocations), not live/peak memory or
frees. Only the call to `servers_of` is counted. Exact equality catches both
cloning owned event content and parsing discarded JSON. It does not claim
constant CPU time: input buffers still have to be received, signed/verified,
and eventually freed; those costs are not eliminated or benchmarked here.

Five additional tests characterize existing semantics: valid/malformed ignored
capability content; strictly newer replacement and first-wins equal timestamps;
server JSON fallback, tag precedence, encryption and search; positive/range
price tags and omission of nonpositive prices; requested-kind filtering,
capability deduplication and deterministic server sorting. Capability order is
not guaranteed because assembly traverses a HashMap.

## Recorded TDD evidence (2026-11-29)

Base: `f18b5eacf38776a214cbf3d7779fe2207580cbee`.
Evidence: `/var/lib/hermes/workspace/cvm-discovery-evidence-20261129`.

| Source | Small calls / requested bytes | Rich calls / requested bytes |
|---|---:|---:|
| RED, unchanged base | 12 / 4,893 | 10,292 / 2,058,181 |
| GREEN | 8 / 4,885 | 8 / 4,885 |

- `red-alloc.log`, `red-alloc-hashes.json` and `red-alloc-crate/snapshot/`
  were preserved **before** editing production code. The test failed at its
  allocation equality assertion. An earlier `red.log` records a missing `cc`
  environment issue, resolved by putting the installed GCC wrapper on PATH.
- First GREEN attempt (`green-alloc.log`) exposed an unrelated test assumption:
  capability array ordering differs between randomized HashMaps. The assertion
  now compares sorted capability sets outside measurement. The production fix
  was unchanged. Replaying the final tests against the base
  (`red-replay-final-tests.log`) gives five semantic passes and the same genuine
  allocation failure; `green-final.log` gives six passes, without warnings.
- Replay the current tests against the base with the same command plus
  `--revision f18b5ea` (before any optional Cargo arguments).
- `probe-clippy.log`: focused harness `clippy --offline --all-targets -- -D warnings`
  passes. Alternate Cargo commands follow a `--` separator.
- `workspace-fmt.log`: `cargo fmt --all -- --check` passes;
  `direct-fmt.log` checks the external harness Rust file as well.
- Root-workspace runtime test/build/clippy attempts (`runtime-*.log`) all stop
  at missing `reference/fips/Cargo.toml`, before compiling runtime code.
- The alternative byte-copied workspace containing only `nsite-deck` and
  `myco-napplet-runtime`, with the original root manifest changed only in its
  member list, succeeds: `narrowed-runtime-test.log` has 316 unit tests plus
  integration suites of 3, 12, 14 and 9 tests; build and all-targets Clippy with
  `-D warnings` also pass. `narrowed-runtime-hashes.json` records source identity;
  `check-runtime.py` records the exact copy and validation procedure. These
  tests exercise the complete actual runtime, including existing CVM discovery
  tests, but not the full app/FIPS workspace or a device.

No battery, device CPU-time or network reduction is claimed. Savings are scoped
to discovery assembly of already-owned announcements and unused JSON parsing.
