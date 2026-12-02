# Relay filter borrowed-deserialization regression tests

Requires Python 3.11+, Cargo/Rust, and the dependencies in the project's
`Cargo.lock` (offline runs require an existing Cargo cache).

```sh
python3 tests/relay_filter_borrow/run.py \
  --evidence /tmp/relay-filter-borrow-evidence --label small \
  -- test --offline -j1 -- --nocapture

python3 tests/relay_filter_borrow/run.py \
  --evidence /tmp/relay-filter-borrow-evidence \
  --mode runtime --label runtime \
  -- test --offline -j1 -p myco-napplet-runtime
```

The default small harness extracts the **current exact source** of `Envelope`
(including its implementation), `filters_from`, and the differential-test module.
Only the counting allocator lives separately here. Explicit extraction markers
fail closed if the source layout changes. No replacement parser is used as the
implementation under test. The frozen owned parser in the differential module
is only a baseline oracle.

`--mode runtime` copies the two actual runtime crates unchanged into a reduced
workspace. It excludes unrelated workspace members requiring the unavailable
`reference/fips` checkout, but preserves the root dependency declarations,
patches and lockfile. `--mode root` instead runs Cargo in the original worktree,
so a blocked full-workspace resolution is recorded, not disguised as success.
No runtime source is stubbed or changed. After successful isolated runs, every
resolved external package's name, version, source and checksum is checked
against the real project lockfile. In particular this change was tested with
`nostr 0.44.3`, not a newer approximation.

Each run records Cargo output, exit status, resource/process snapshots and
source SHA-256 hashes. `--target PATH` optionally reuses compatible artifacts.
All builds acquire `.myco-heavy-build.lock` in the worktree's parent directory,
use one build job, disable incremental compilation and debug information.
Do not start concurrent heavy builds outside that lock.

The allocation regression constructs both fixtures **before** measurement,
warms the parser, and counts requested allocation/reallocation bytes on only
the test thread. It compares an 8-byte ignored string with a 256-KiB ignored
string, in both object and array form, permitting a small fixed tolerance.
It neither measures retained/peak memory nor claims zero allocation: the
resulting owned `Filter`s and result vector still allocate.

Observed first RED on the unmodified base parser: object 1,234 vs 263,370 bytes;
array 2,095 vs 264,231 bytes. After the three-line production change: object
511 vs 511 bytes; array 703 vs 703 bytes. These are regression observations,
not a throughput benchmark or a cross-platform allocation-size guarantee.
Differential tests compare exact errors and ordered owned results across
missing/scalar/object/array, valid fields, ignored nested values, malformed
fields and competing-error cases. Runtime tests additionally exercise query
and subscribe error precedence, wire envelopes, and object/singleton parity.
