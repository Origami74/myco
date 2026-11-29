# Neighborhood receive decode regression

Run independently of the FIPS workspace dependency:

```sh
CARGO_BUILD_JOBS=1 cargo test --locked \
  --manifest-path myco-core/tests/neighbor_decode/Cargo.toml -- --nocapture
```

`build.rs` compiles the **actual decode expressions** from `service.rs` and
`wire.rs` into typed wrappers. No alternate decoder implementation or mock Nostr
type is substituted. The harness deliberately does not compile the surrounding
WebSocket loops, admission rules, or FIPS runtime; the normal core protocol suite
is still needed when `reference/fips` is available.

The allocator test measures only decoding an already parsed Value, not fixture
creation, signature verification, or the initial JSON parse. A nested ignored
48 KiB extension must not add a second allocation proportional to its size.
All three EVENT paths and the REQ filter path are measured. The 4 KiB allowance
leaves room for small fixed-cost allocations (Filter's unknown-field handling
still has some) without depending on absolute allocator implementation details.

Differential cases compare acceptance, owned output, and event signature
verification against the original `from_value(value.clone())` strategy. Malformed
field diagnostics are reported separately because callers discard decode errors.
Missing client payloads and mixed valid/invalid filter selection are covered.
This does not claim full network protocol or physical-device coverage.

The standalone lockfile is seeded from the repository lockfile and dependencies
are pinned to its Nostr/Serde versions. To run against original sources without
editing the checkout, set `MYCO_NEIGHBOR_SOURCE` to a directory containing the
original `service.rs` and `wire.rs`. `build.rs` tracks this environment variable
and both source files. A baseline run should fail only the allocator regression.
