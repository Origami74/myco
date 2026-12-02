# Inbound relay adapter regression tests

Run from the repository root:

```sh
cargo test --locked --manifest-path myco-core/tests/relay_event_out/Cargo.toml
```

This standalone test workspace avoids the core crate's unrelated local
`reference/fips` dependency. Its build script extracts and compiles the actual
`event_out` function from `myco-core/src/relay_pool.rs`, against the project's
pinned rustic-applesauce revision and nostr version. It does not duplicate the
optimized adapter. Keep the lockfile: the project's nostr 0.44.3 is yanked and
cannot be newly resolved without the existing lock.

The allocation regression requires the owned large content buffer to survive
conversion at the same address. Compatibility tests compare complete results
against the old JSON Value roundtrip, including its accepted alternate key/ID
encodings and overflowing-kind truncation, as well as malformed inputs and
cryptographic verification failures.
