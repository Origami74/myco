# Outgoing custom-relay wire regressions

Run explicitly from this directory (this is a standalone workspace, not included
in root `cargo test`):

```sh
CARGO_BUILD_JOBS=1 cargo test --locked -- --nocapture
CARGO_BUILD_JOBS=1 cargo clippy --locked --all-targets -- -D warnings
```

On the shared agent host, serialize builds with
`flock /var/lib/hermes/workspace/.myco-heavy-build.lock` and check available memory
and existing Cargo/Gradle processes first. The crate disables debug info and
incremental compilation to reduce build resources.

The build script extracts the actual outgoing EVENT, REQ and CLOSE expressions
from `remote_backend.rs`, and includes the production `remote_wire.rs` directly.
Extraction deliberately depends on source delimiters; update the adapters when
the actor changes. Protocol tests compare parsed JSON values, not object-key
ordering, and verify the serialized event signature.

Allocation tests count allocation/reallocation requests whose size exactly
matches the large fixture payload. They caught the old JSON DOM copies and no
longer observe those payload-sized requests. This is a targeted regression
heuristic, **not** proof of allocation-free encoding or a measurement of RSS,
CPU time, energy or battery life. Different allocation capacities can evade this
probe. Serialization still allocates the final wire string and may allocate
other internal buffers.

This harness does not compile or run the socket actor or its full embedded-relay
integration tests. Run `cargo test -p myco-core remote_backend` in a fully
provisioned checkout before merge, plus the normal workspace gates. Android/JNI,
real external relay and physical-device validation remain separate.
