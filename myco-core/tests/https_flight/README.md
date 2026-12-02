# HTTPS single-flight shared-body regression

A small standalone crate that runs the **actual production single-flight get
implementation and runtime HTTPS seam** without building Myco's full dependency
graph. `build.rs` copies complete items verbatim from:

- `myco-core/src/resource_https.rs`: `Gate`, `Flight`, `NappletHttps` and the
  entire `impl HttpsFetcher for NappletHttps`;
- `myco-napplet-runtime/src/seams.rs`: `HttpsFetcher`, HTTPS errors, `NoHttps`;
- `myco-napplet-runtime/src/testing.rs`: `MemHttps` and its implementations;
- `myco-core/src/account.rs`: the entire `load_picture` method, compiled in a
  fixture account against the actual extracted `HttpsFetcher` seam.

For the single-flight tests, only the transport-side `Inner` and `Inner::fetch`
are substituted. The fake
transport is counted and semaphore-gated; it yields an 8192-byte deterministic
body or a cap error. All callers are explicitly polled to pending before the
fetch is released, avoiding sleep-based overlap assumptions. The ownership
regression calls through `&dyn HttpsFetcher`, holds all eight successful bodies,
and checks their vector data pointers are identical, their contents match, and
they remain readable after flight cleanup. This assertion works on both the old
`Vec<u8>` and new `Arc<Vec<u8>>` results.

## Run

From the repository root (Rust 2021-capable toolchain and a C linker required):

```sh
CARGO_BUILD_JOBS=1 cargo test --offline --locked \
  --manifest-path myco-core/tests/https_flight/Cargo.toml --lib -- --nocapture
CARGO_BUILD_JOBS=1 cargo clippy --offline --locked \
  --manifest-path myco-core/tests/https_flight/Cargo.toml --all-targets -- -D warnings
```

On the constrained implementation host every compilation was run under
`flock /var/lib/hermes/workspace/.myco-heavy-build.lock`, with
`CARGO_BUILD_JOBS=1`, after checking memory and active processes. The toolchain
was Rust 1.98.1; the C linker was made available by adding
`/nix/store/w88q44gqd1qg5wmkk7v0h97rpiqvam0l-gcc-wrapper-15.3.0/bin` and
`/nix/store/rm982p6i9ry7rwq5jn638kdpv0a2331f-binutils-wrapper-2.46/bin`
to `PATH`. An initial compilation attempt was blocked by missing `cc`; this was
resolved before recording the behavioral RED.

## Recorded evidence

- `red.log`: before any production edits, on base
  `f18b5eacf38776a214cbf3d7779fe2207580cbee`, ran
  `cargo test --offline --manifest-path myco-core/tests/https_flight/Cargo.toml
  --lib tests::overlapping_callers_share_one_body_allocation -- --exact --nocapture`.
  **0 passed, 1 failed**, exit 101: unequal live data pointers, with the expected
  message `overlapping HTTPS callers must retain the same body allocation`.
- Only then changed `get` and the seam to return `Arc<Vec<u8>>` and removed
  the `try_unwrap`/deep-clone conversion. Updated affected fetchers/assertions.
- `green.log`: final harness **5 passed, 0 failed**, exit 0. Covers shared body
  identity/content/lifetime, offline and breaker gates before joining, cancellation
  and a fresh fetch after cleanup, separate URL/cap flight keys, shared failure
  propagation, `NoHttps`, and the adapted runtime `MemHttps` bytes/caps/errors.
  The MemHttps extraction/test was added after the initial four-test GREEN to
  compile-check the affected runtime fixture too; the pointer regression is
  unchanged apart from formatting since RED.
- `clippy.log`: focused crate, all targets, `-D warnings`: exit 0.
- `rustfmt --edition 2021 --check` on all changed Rust source and
  `git diff --check`: exit 0.

## Account ownership-boundary follow-up

Independent review found that `load_picture` still returned `Option<Vec<u8>>`
while its HTTPS result had become `Arc<Vec<u8>>`. Before editing production,
`build.rs` was extended to extract the whole method verbatim and
`src/account_picture.rs` added tests using the real seam with fixture services.

- `account-red.log`: `cargo test --offline --locked --manifest-path
  myco-core/tests/https_flight/Cargo.toml --lib account_picture:: -- --nocapture`
  exited **101**, with **E0308** at the extracted production `Some(bytes)`:
  expected `Vec<u8>`, found `Arc<Vec<u8>>`. This was the only compile error.
- Then changed only the final production return to
  `Some(Arc::try_unwrap(bytes).unwrap_or_else(|shared| (*shared).clone()))`.
  The local-store path and account's owned return type remain unchanged.
- `account-green.log`: full focused suite **7 passed, 0 failed**, exit 0,
  without warnings. The two new tests prove unique ownership transfers the
  vector allocation without copying and shared ownership produces independent
  mutable owned bytes without changing the retained shared body.
- `account-clippy.log`: all targets, `-D warnings`, exit 0. A fixture macro
  re-export initially triggered a Clippy warning; naming the fixture macro
  explicitly resolved it without changing production or test assertions.
- `rustfmt --edition 2021 --check` on account.rs and all harness Rust files,
  and `git diff --check`: exit 0. The editor's automatic Rust-2015 lint probe
  rejected existing async syntax; the explicit edition-2021 checks succeeded.
- Memory/process check before compilation: 1.4 GiB available, swap nearly full,
  no active compiler. All compile commands used the shared `flock` and
  `CARGO_BUILD_JOBS=1`; no full workspace build was attempted.

The account fixture substitutes context/blob services, URL validation, hash
helpers and tracing. It exercises the HTTPS ownership return with no blob hash;
these tests do not validate policy, hashing, persistence or the rest of Account.
The production method and seam are extracted without rewriting their bodies.

## Scope and limitations

This is **not full integration validation**. It does not compile the whole
`myco-core` or runtime crates, nor run TLS/HTTP/DNS, redirects, streaming caps,
real fetch timeouts, MIME sniffing or blob storage. Production `Inner::fetch`
and `fetch_https` are not included. The runtime consumer only reads the body;
its existing `&body` accesses can use Arc deref coercion without an owned copy.
The existing production HTTP unit tests have been adapted, and the existing
single-flight unit test now also checks `Arc::ptr_eq`, but those full-crate
unit tests were not run on this memory-constrained host.

The regression proves one live body allocation is retained by all overlapping
callers instead of distinct copied bodies; it is not an allocator benchmark,
latency measurement, or device-wide CPU/battery claim. No single-caller speedup
is promised. No HTTP policy, flight key, driver lifetime or cleanup behavior was
changed. The public Rust seam's return type changes, so out-of-tree fetcher
implementations must adapt too; the napplet protocol is unchanged.
