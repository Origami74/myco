# NIP-44 shape gate regression

The runtime unit tests include `mod.rs` from `nap::encrypted`. The same tests
can run without the FIPS checkout and full runtime dependency graph:

```sh
CARGO_BUILD_JOBS=1 cargo test --manifest-path myco-napplet-runtime/tests/nip44_shape/Cargo.toml -- --nocapture
CARGO_BUILD_JOBS=1 cargo clippy --manifest-path myco-napplet-runtime/tests/nip44_shape/Cargo.toml --all-targets -- -D warnings
```

`build.rs` extracts the exact production `looks_like_nip44` function, without
rewriting it. The harness does not compile `reveal`, signer integration or the
runtime module wiring. Full runtime/workspace tests remain required before merge.
On shared constrained hosts, hold the common heavy-build lock around these commands.

The allocator regression measures only the gate on prebuilt large valid,
malformed-tail and plaintext inputs. Thread-local counting includes allocation,
zeroed allocation and reallocation, excluding unrelated test threads. The
original allocating predicate remains as a differential oracle for length/version,
truncation, padding, canonical trailing-bit, invalid alphabet, Unicode and chunk
boundary cases. No battery or latency measurement is asserted.
