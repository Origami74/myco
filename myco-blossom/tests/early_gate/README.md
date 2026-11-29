# Early upload gate regression

Run from the repository root:

```sh
CARGO_BUILD_JOBS=1 flock /var/lib/hermes/workspace/.myco-heavy-build.lock \
  cargo test --offline --manifest-path myco-blossom/tests/early_gate/Cargo.toml
```

This standalone workspace avoids the unrelated local `reference/fips` dependency.
`build.rs` compiles the real filesystem store and server verbatim (only the
module path is redirected, and a child test module is appended). The BlobStore
trait is extracted verbatim from `nsite-deck/src/seams.rs`; no server behavior is
stubbed. Tower and futures-util are test-harness-only dependencies. Build output
can be placed outside the checkout with `CARGO_TARGET_DIR`.

The route tests exercise Axum's real `PUT /upload` handler and DefaultBodyLimit
with explicit ConnectInfo. A poll-counted stream detects premature body reads.
They do not assert transport-level behavior: an HTTP server/proxy can buffer
network data independently. This server is not currently bound by myco-core,
so this regression does not establish any app idle-power improvement.
