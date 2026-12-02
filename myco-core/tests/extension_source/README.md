# ExtensionSource routing: exact-source regression harness

Run from the repository root:

```sh
CARGO_BUILD_JOBS=1 cargo test --locked --manifest-path myco-core/tests/extension_source/Cargo.toml
```

This standalone workspace compiles the **whole current** production
`myco-core/src/neighbor/updates/sources.rs` using `#[path]` inside
`neighbor::updates::sources`. It uses the real `nsite-deck::PeerSource`, nostr,
and myco-napplet-runtime dependencies. No routing algorithm is copied.

`neighbors.rs` is an explicit double: ordered record snapshots, get policy,
blob-read permission, scoped local/remote fixture maps, SHA-256 validation,
remote-success scoped persistence, manifest maps, and counted call logs.
The primary test gives eligible A remote valid bytes and eligible B the same
local bytes. It asserts the bytes, zero remote calls, and no write into A.

Verified baseline f18b5eacf38776a214cbf3d7779fe2207580cbee:
**7 passed; 1 failed**, exit 101. The primary failure is remote count **1 vs 0**;
trace `[Records, Local(1), Remote(1), Write(1)]` also records the incidental
write to A. The no-write assertions follow the remote-count assertion and
therefore are not reached on this baseline. Original actual output:
`/var/lib/hermes/workspace/extension-local-first-evidence-20261130/red.log`.

Passing controls cover denied gets, denied local blob reads, remote fallback
and retention, missing weak owner, exhausted sources, local record ordering,
and NeighborhoodSource's single-neighborhood scope.

## Limits

This is focused **routing evidence with doubles, not real Neighbors integration**.
It does not exercise real scoped persistence, held-file fallback, policy storage,
link discovery, HTTP, timeouts, response caps, or actual remote verification.
The modeled hash check and write make the routing consequences observable but
are not independent evidence for production storage/network behavior. Manifest
methods compile against real nostr types but their behavior is not tested here.
Only the production source-routing module is included by path; NeighborhoodId,
policy, constants, and Neighbors are test doubles.

After the two-pass lookup fix: **8 passed; 0 failed**. In the regression, the
trace is `[Records, Local(1), Local(2)]`, with no remote fetch or write.

The standalone lockfile is independent of the application lockfile. These tests
are not a full-workspace, application dependency-lock, Android, or device pass.
On memory-constrained shared hosts serialize this command with other builds;
all Cargo builds should use `CARGO_BUILD_JOBS=1`.
