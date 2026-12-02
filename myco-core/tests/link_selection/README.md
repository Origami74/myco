# Link-selection allocation regressions

Standalone, offline-capable host harness for `Links::carrying` and
`Neighbors::link_may_see`. It is intentionally a separate workspace: no FIPS,
Android, networking or full application build is needed. Dependencies are pinned
in this harness's lockfile; there are no new production dependencies.

From the repository root (the lock path below is this investigation's shared
heavy-build lock; use an appropriate equivalent elsewhere):

```sh
free -m
ps -C cargo,rustc,cc1,ld,java -o pid,comm,rss,args
CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
CARGO_PROFILE_TEST_DEBUG=0 \
flock /var/lib/hermes/workspace/.myco-heavy-build.lock \
  cargo test --offline --locked \
  --manifest-path myco-core/tests/link_selection/Cargo.toml -- --nocapture
```

Do not start alongside another heavy build. For a cold dependency cache, fetch
separately before using `--offline`. During this investigation `CARGO_TARGET_DIR`
was set to the inactive, previously built
`/var/lib/hermes/workspace/nearby-filtered-links-evidence-20261129/target` to reuse
dependencies. That absolute path is not baked into the harness.

## Real-source coverage and fixture seams

`build.rs` reads current production sources on every relevant source change:

- Complete `link.rs`, including every existing unit test, plus our regression
  module injected as a child to permit private saved-link fixture construction.
- Complete `id.rs`, `store.rs` (including their unit tests) and `extensions.rs`.
  The store file only gains a runtime import alias; its implementation is intact.
- Verbatim `link_may_see`, `record`, `Provenance`, `Kept`, `unmuted`, and `shared`
  from `data.rs`, and the actual `updates::extension_for` mapping/constants.
  Extraction asserts unique start markers and required end markers: changed
  boundaries fail the build rather than falling back to a handwritten predicate.
- Actual `Offer`, `Reach`, napplet and nsite kind constants, extracted from their
  defining files. No reimplementation of the selection or policy algorithms.

The `Neighbors` shell has only `links` and in-memory `records`. Its `records()`
clones that fixture vector instead of invoking application lifecycle/store/Nearby
integration. Therefore the *absolute* successful visibility allocation count is
fixture-specific; it includes unchanged downstream record cloning and author
hex formatting. The assertions require independence from link count/offer size,
not an allocation-free entire visibility policy. Missing-link and no-record
cases isolate the zero-allocation membership predicate. A two-String
`NappletIdentity` shim typechecks the unrelated store token-key helper; it is
not used by selection or policy tests. These seams do not claim to test the
complete `data.rs`, live delivery, history serving, radios, persistence races,
or on-device integration. Only the isolated extracted `data` fixture module
allows `dead_code`, since some production helpers are unused in this harness;
all other lint classes remain enabled.

The allocator delegates to `System` and counts allocation, zeroed allocation,
and reallocation calls/bytes only on the measured thread. Fixtures/signing,
assertions, logging, and other test threads are outside measurement. No elapsed
time thresholds, warmed lookup requirement, or benchmark-derived behavior.

## Assertions and sequential TDD evidence

Allocation assertions were written and observed failing **before** each
corresponding production fix. Both RED states and complete logs are preserved in
`/var/lib/hermes/workspace/link-selection-evidence-20261130`.

1. `carrying_allocates_only_for_selected_owned_snapshots`: 128 unrelated 16 KiB
   signed offers must produce an empty vector with zero allocation. Two selected
   links must have the same allocation cost with 1 tiny versus 128 large unrelated
   links. Full `Link` equality, saved insertion order (not ID sort), ephemeral
   state, pending data, owned mutation isolation and lock release are checked.
   RED: miss `(1025 calls, 2221330 bytes)`; hits `(26, 2996)` versus
   `(1042, 2223341)`. After filtering under the saved mutex before cloning:
   miss `(0, 0)`; both hits `(18, 2811)`.
2. `visibility_does_not_snapshot_even_matching_links`: written and run with
   **only the first fix applied**. Uses 1 versus 128 links all carrying the target
   neighborhood, so the first fix cannot mask unnecessary matching snapshots.
   RED: hit `(12, 2429)` versus `(1033, 2271174)`; missing-link and no-record
   cases `(9, 2185)` versus `(1030, 2270930)`. After reusing `Links::carries`:
   hits both `(3, 244)`; missing-link/no-record both `(0, 0)`.
3. Behavioral visibility coverage: local publishing, pulled events, push hop and
   forwarding permission, source-link echo exclusion, wrong neighborhood,
   absent/unknown/noncarrying links, missing record, muted authors, all six
   update kinds and their share-off policies; get-off remains independent and
   ordinary posts are unaffected by update share-off switches.

The final harness run passes 35 tests, including the existing full-file unit
suites. Full workspace/Android builds and physical-device checks were not run
under the investigation's memory constraints. This change does not alter wire
formats, network behavior, warming, or responsiveness policy.
