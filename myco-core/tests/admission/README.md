# Admission-before-cloning focused tests

Run from the repository root:

```sh
CARGO_BUILD_JOBS=1 flock /var/lib/hermes/workspace/.myco-heavy-build.lock \
  cargo test --manifest-path myco-core/tests/admission/Cargo.toml
```

This separate workspace avoids the root workspace's unrelated
`reference/fips` checkout requirement. It uses real path dependencies for
`myco-cache`, `myco-relay`, `nsite-deck` and `myco-napplet-runtime`, plus the
same `nostr` event type and Tokio semaphore/runtime as production. The LMDB
stores are scratch stores removed by their ordinary drop implementations.

- `keep_seen.rs` is included directly, including its ordinary unit tests.
- `build.rs` copies the complete `Content::remember` and `Content::keep_seen`
  methods verbatim from production source at build time. It also copies the
  three fields they use, their two admission/batch constants and the actual
  `tiered::is_private` predicate. The reduced `Content` only omits unrelated
  fields and methods; no admission, filtering, cloning, cache insertion or
  relay implementation is substituted. Source changes trigger regeneration.
- This is focused method coverage, not a full `myco-core` integration build.
  The small brace-balanced extractor targets these existing source items,
  not arbitrary Rust syntax; adjust it if their syntax changes.
- A thread-local allocator observation brackets synchronous `remember`
  only. A single 32 KiB note exposes payload cloning without confusing it
  with the intentionally retained small `Vec<&Event>` allocation. No-runtime
  and fully-held-permit cases both reject without a payload-sized allocation.
- Iterator sentinels assert rejected keep-seen calls never visit the input,
  while an accepted call stops at its batch limit after filtering. Cache
  tests also exercise the real cache's contents, private-kind filtering,
  keep-kind routing with/without a tap, empty-batch permit release and the
  tap's independent write when cache admission is saturated.

The standalone lockfile and build directory are local artifacts, ignored
here; the root workspace manifests/lockfile are not changed.
