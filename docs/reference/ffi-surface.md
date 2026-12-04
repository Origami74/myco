# FFI Surface (Kotlin ↔ Rust)

The contract between the Kotlin shell and `libmyco_core.so`. It is a **JNI +
JSON-over-strings reducer**: Kotlin dispatches an action, Rust returns the whole
state. Beside the reducer are a few per-purpose entry points that need bytes or
blocking. Source of truth: [`action.rs`](../../myco-core/src/action.rs),
[`state.rs`](../../myco-core/src/state.rs), [`jni_abi.rs`](../../myco-core/src/jni_abi.rs)
(Android-only — host `cargo test` never compiles it), and
[`NativeCore.kt`](../../android/app/src/main/java/app/myco/core/NativeCore.kt).
This page is a map, not the contract; when they disagree, the code is right.

---

## Opaque handle

```kotlin
object NativeCore {
    external fun initializeAndroidContext(context: Context)   // once, before appNew
    external fun appNew(dataDir: String, appVersion: String): Long
    external fun appFree(handle: Long)
    external fun stateJson(handle: Long): String              // read (no rev bump)
    external fun refreshJson(handle: Long): String            // == dispatch Tick
    external fun dispatchJson(handle: Long, actionJson: String): String
}
```

`appNew` builds the `AppRuntime` — identity, content layer, relay and Blossom
servers, a Tokio runtime — and never panics: a failure lands in `state.error`.
One handle per process, held by `MycoCore`. JNI symbols are
`Java_app_myco_core_NativeCore_<name>`.

## The reducer

```
dispatch(actionJson) → stateJson
```

- Actions are internally tagged: `{"type": "snake_case", ...camelCaseFields}`.
- The state carries a monotonic **`rev`**; Kotlin skips a redraw when it has not
  moved. `GetState` does not bump it; everything else does.
- **Spawn, never block.** Anything that waits on the network or a peer is
  spawned on Tokio inside the reducer and its result lands in a later snapshot.
  Kotlin polls `stateJson` at 1 Hz and after each dispatch.

### Actions

| `type` | fields | what |
|---|---|---|
| `get_state` | — | Pure read; does not bump `rev`. |
| `tick` | — | Advance time-based work; bumps `rev`. |
| `start_node` | — | Start the embedded FIPS node (spawns its transport loops). |
| `stop_node` | — | Stop the embedded FIPS node. |
| `set_ble_enabled` | `enabled`: bool | Master switch for the BLE L2CAP transport. |
| `set_wifi_aware_enabled` | `enabled`: bool | Master switch for the Wi-Fi Aware bulk lane. |
| `open_nsite` | `link`: String | Resolve a pasted nsite link / `<host>` and drive its sync to readiness (author-signed manifest + its blobs): local store, then neighborhoods getting `nsite-updates`, then the public internet. |
| `import_nsite` | `dir`: String | DEV-ONLY side-load: import an already-signed manifest + blobs from a bundle directory (`<dir>/manifest.json` + `<dir>/blobs/<sha256>`). |
| `add_to_library` | `link`: String | Pin a site to the Library (exempt from eviction; eviction itself is P5). |
| `remove_from_library` | `link`: String | Unpin a site from the Library. |
| `forget_nsite` | `link`: String | Forget a single nsite: remove it from the Library and the Apps grid. |
| `fetch_napplet` | `pointer`: String | Fetch a napplet by `naddr` (or `<npub>:<dtag>`), verify it, and store it locally: local store, then neighborhoods getting `napplet-updates`, then the public internet. |
| `install_napplet` | `pointer`: String, `granted`: Vec<String> | Record what install review granted, and pin the napplet to the Library. The review stays up with `installing` while the bytes download, then turns `added` (or shows `error`); ignored once `added`. |
| `forget_napplet` | `pointer`: String | Unpin a napplet and drop its grants. |
| `set_napplet_grant` | `pointer`: String, `domain`: String, `allowed`: bool | Allow or withdraw one capability for an installed napplet, from its sheet. |
| `dismiss_napplet_review` | — | Close the install-review screen — unanswered, or after an install (`added`). |
| `check_nsite_updates` | `auto`: bool (default `false`) | Check relays for newer versions of installed nsites and napplets and stage/apply them (`docs/design/nsite/nsite-updates.md` §3.1). `auto: true` is an automatic trigger: skipped if a check started in the last 30 min or is running, and reports no result. Absent or `false` is the user's button: always runs (joins a running check) and bumps `updateCheck.generation`. |
| `wipe_stores` | — | Clear the local relay + Blossom + Library + site status (dev/test reset). |
| `wipe_cache` | — | Clear the local relay + Blossom **except** what backs pinned nsites, and empty the shell cache (Settings → Storage → "Clear local database"). |
| `clear_cache` | — | Empty the shell cache (events and blobs that only passed through). Nothing kept is touched (Settings → Storage → "Clear cache"). |
| `set_cache_limits` | `eventBytes`: u64, `blobBytes`: u64 | Set the shell cache budgets, clamped to 16 MiB..=64 GiB. Applied at once and persisted. |
| `set_offline_only` | `enabled`: bool | Toggle "mesh-only": when enabled, never use the public relays or Blossom servers — fetch only from neighborhoods. |
| `set_custom_relay` | `url`: String | Point the event store at a **custom relay**, or back at the built-in one with an empty `url`. |
| `set_custom_blossom` | `url`: String | Point the blob store at a **custom Blossom server**, or back at the built-in one with an empty `url`. |
| `set_aware_data_paths` | `count`: u8 | Report how many concurrent Wi-Fi Aware data paths this chipset supports (`Characteristics.getNumberOfSupportedDataPaths()`), which is what the Aware UDP socket pool is sized to. |
| `create_neighborhood` | `name`: String, `autoAccept`: bool | Start a neighborhood (random id), or with `autoAccept` join the one derived from that name. |
| `create_link_invite` | `neighborhoods`: Vec<String>, `from`: Option<String> | Make a one-time link invitation carrying these neighborhood ids (hex); it appears as `neighborhoods.invite`, a `https://napplet.link/neighborhood/join#invite=…` for a QR code, share link or NFC tag. `from` is the inviter's name, shown on the other phone. |
| `clear_link_invite` | — | Drop the shown invitation (it still expires on its own). |
| `join_link` | `invite`: String, `accept`: Vec<String>, `name`: Option<String> | Join a link from a scanned invitation, accepting `accept` of its neighborhoods. `name` goes to the inviter only. Spawn-not-block; the outcome lands in `neighborhoods.status`. |
| `answer_link_neighborhood` | `linkId`: String, `neighborhood`: String, `accept`: bool | Answer a neighborhood a peer asked to add to a link. |
| `share_on_link` | `linkId`: String, `neighborhood`: String | Offer one of our neighborhoods on an existing link (the peer is asked). |
| `end_link` | `linkId`: String | End a link, telling the peer when they can be reached. |
| `drop_from_link` | `linkId`: String, `neighborhood`: String | Stop carrying one neighborhood on one link, telling the peer. |
| `set_neighborhood_policy` | `neighborhood`: String, `publishHops`: u8, `backlogHops`: u8, `passOn`: bool | A neighborhood's reach (the Posts reach presets). |
| `set_neighborhood_blob_hops` | `neighborhood`: String, `hops`: u8 | How far a neighborhood pushes uploaded blobs (0: not at all). |
| `set_neighborhood_extension` | `neighborhood`: String, `extension`: String, `share`: bool, `enabled`: bool | Turn sharing (`share: true`) or getting (`share: false`) an extension's updates (`napplet-updates`, `nsite-updates`, `myco-release`) on or off in a neighborhood. |
| `rename_neighborhood` | `neighborhood`: String, `name`: String | The user's local name for a neighborhood. |
| `leave_neighborhood` | `neighborhood`: String | Stop carrying a neighborhood on every link, and forget it. |
| `set_nearby` | `enabled`: bool | Turn Nearby on or off: the `nearby` neighborhood and the ephemeral links to devices in reach. Off ends those links. Kept in `neighborhoods.json`; shown as `neighborhoods.nearby`. |
| `nearby_heard` | `secret`: String (8 hex) | A nearby secret heard in another phone's BLE advert; offered as a proof when setting up nearby links. The secret to advertise is `neighborhoods.nearby.secret`. |

`Option<String>` fields are omitted when absent. `link` for an nsite is a
pasted link or a bare `<host>` label; `pointer` for a napplet is an `naddr…` or
`<npub>:<dtag>`.

### State

`AppState` in [`state.rs`](../../myco-core/src/state.rs), `camelCase`. The
big fields, by layer:

| Field | Layer | What |
| --- | --- | --- |
| `rev`, `error`, `appVersion`, `multipathCore` | — | bookkeeping; `error` is empty when healthy |
| `identity` | 4 | `ownNpub`, `ownPubkeyHex`, `nodeAddrHex`, `fipsAddr`, the mesh ULA |
| `node`, `ble`, `bleAdverts`, `blePeers`, `wifiAware`, `peers` | 4 | node status; per-lane radio status; the merged per-peer diagnostics rows (state, transport, every multi-path link, RTT, attempts, and `linkName`: the name the peer gave in its neighborhood invitation, when linked). A row's `state` is `connected`, `seen-unidentified` or `unreachable` |
| `neighborhoods` | 2 | `list` (each neighborhood: id, name, `autoAccept`, how many links carry it, its policy, and the extensions it gets (`get`) and shares (`share`)), `links` (each link: peer name, neighborhoods carried, pending additions), `peers` (linked people with `reachable` and their neighborhoods), the open `invite`, and the last link action's `status` |
| `sites`, `library`, `updateCheck` | 1 | per-nsite sync state (`syncing` / `ready` / `unreachable` / `incomplete`, files pulled/total, staged update); every installed app with `kind`, `granted`, `pointer` |
| `nappletReview`, `nappletDomains` | 1 | a fetched napplet awaiting install review (loading / installing / added / requires / grants / error; `added` once the download landed — the sheet stays up offering Open until dismissed; `installed` when it is already in the Library, `ready` when its files are on this phone too, and `unreviewed` — what an installed copy's update would add that was never reviewed; Add is offered when not installed or `unreviewed` is non-empty, "Download again" when installed but not `ready`, and neither otherwise); every grantable NAP |
| `cache`, `relayBackend`, `blobBackend`, `pendingRelayUrl`, `pendingBlossomUrl`, `offlineOnly` | 3 | store counts; custom backends and their health |

---

## Beside the reducer

### The gateway

```kotlin
external fun gatewayGet(handle, host, path, range, allowSync): ByteArray
```

Called from `NsiteActivity`'s `shouldInterceptRequest` for every request a
site's WebView makes. Returns `[u32 BE header-len][header JSON][body]`; the
header is `{status, contentType, headers}`. Blocks while the in-process
gateway serves from the local relay and Blossom — it runs on the WebView's
worker thread, never the UI thread.

### The account

```kotlin
external fun accountRevealNsec(handle): String   // "" while logged out
external fun accountAvatar(handle): ByteArray    // empty while there is none
```

### Nearby

```kotlin
external fun nearbySecret(handle): String        // 8 hex; "" while Nearby is off
```

Polled by `NearbyBeacon` every 2 s (10 s in the background) for the BLE
advert, so it builds no state snapshot.

The account's view (`account` in the state: status, npub, name, picture,
`avatarRev`, …) rides the reducer; these two do not. The secret stays out of
every state snapshot and is fetched only after the Account page's warning. The
avatar is bytes; fetch again when `avatarRev` changes. Actions:
`account_logout`, `account_new_guest`, `account_login_nsec { nsec }`,
`account_login_signer { pubkey, package }`, `account_refresh`.

### The external signer (NIP-55)

```kotlin
external fun signerNextRequest(handle, timeoutMs): String   // "" on timeout; blocks
external fun signerRespond(handle, id, result, error)
```

For a signer-app login. A request is `{id, type, payload, currentUser,
package}` (`type` is `sign_event`, `payload` the unsigned event JSON); the
answer is the signed event JSON or the bare signature, or an `error`. Rust
checks the event before using it.

### The napplet channel

```kotlin
external fun nappletShellPage(): String        // the trusted shell HTML, from the APK
external fun nappletRuntimeObject(): String    // the name the shell's channel object is injected as
external fun nappletOpen(handle, pointer): String              // resolve + verify → {ok, sessionId, shellHost, title, error}
external fun nappletFrame(handle, sessionId, frameJson): String     // one frame in, JSON array of frames out
external fun nappletNextFrames(handle, sessionId, timeoutMs): String // long poll for pushed frames; BLOCKS
external fun nappletSetAppearance(handle, sessionId, dark: Boolean)  // NAP-THEME light/dark; after open + on uiMode change
external fun nappletNewerVersion(handle, sessionId): String      // served aggregate if newer than the window's, else ""
external fun nappletClose(handle, sessionId)
```

`nappletOpen` takes no grant list: grants are read from the library on the Rust
side, so an intent that starts `NappletActivity` cannot hand a napplet
capabilities the user never approved. Frames are `{channel: "shell" | "napplet"
| "relaunch" | "open-external" | "review-napplet", ...}`; `NappletActivity` drives
them off the main thread — one at a time until `shell.init` has answered,
concurrently after — and posts replies to the shell. A `relaunch` frame recreates
the activity. `open-external` (`{url}`) and `review-napplet` (`{pointer}`) are
NAP-LINK host commands for the window, never posted to the shell: the first opens
the browser (confirming unless the user just touched the napplet), the second
dispatches `fetch_napplet` and draws the install-review sheet over the napplet.

`nappletNewerVersion` answers whether an update moved the napplet's served
(pinned) version past the one this window's session opened: the new version's
aggregate, or `""` while the window is current or the session is gone. It reads
the relay, so it runs off the main thread. `NappletActivity` asks it when the
window returns to the foreground and offers a restart — once per version.

### The BLE byte bridge

Kotlin owns the radio (`BleService`: scanning, advertising, L2CAP CoC
sockets); Rust owns the protocol. `bleBridgeNew(appHandle, radio)` hands Rust
a callback object; Rust asks it to connect/listen and Kotlin delivers bytes back
with `bleDeliverInbound`, `bleDeliverConnectResult`, `bleChannelDeliverRecv`,
`bleChannelClosed`, and scan/advert state with `bleDeliverScan`,
`bleDeliverAdvertName`, `bleDeliverScanningState`,
`bleDeliverAdvertisingState`. Outbound bytes are pulled with
`bleChannelNextSend` (blocking, per channel). Design:
[ble-interop.md](../design/fips/ble-interop.md).

### Platform peers (Wi-Fi Aware, LAN)

```kotlin
external fun awarePeerFound(npub, addr, lane)   // "aware" or "udp"
external fun awarePeerLost(npub, lane)
external fun awareSetDiscovering(on)
external fun nextUdpTransportFd(lane, sinceVersion, timeoutMs): Long  // the node's socket, for Kotlin to bind to the Aware network
```

No byte bridge: fips's own UDP transport dials the address Kotlin pushes.
`nextUdpTransportFd` returns a new version with fd `-1` when the node stops:
Kotlin keeps only the number, never a dup, so the stopped node's socket closes
and the next node can bind the same port.
Design: [wifi-aware-interop.md](../design/fips/wifi-aware-interop.md),
[ap-lane.md](../design/fips/ap-lane.md).

### The TUN

```kotlin
external fun tunStartPump(fd): Boolean   // the core pumps this TUN fd natively
external fun tunSwapPump(fd): Boolean    // move the pump to a new tunnel; BLOCKS ≤ 2 s
external fun tunStopPump()
external fun setUpstreamDns(servers)     // where non-.fips queries go
external fun setSocksExit(proxy)
```

The `VpnService` hands the core a duplicate of its TUN fd; two native threads
move the packets (`fips_host::tun::Pump`). On a route change it establishes the
new tunnel, swaps, then closes the old one. Design:
[../design/fips/mesh-stack.md](../design/fips/mesh-stack.md#the-system-tun).

---

## Rules that hold everywhere

- Kotlin never waits on the mesh inside a reducer call.
- Anything that **blocks** says so in its Kotlin doc and is called off the main
  thread: `nappletNextFrames`, `nappletNewerVersion`, `bleChannelNextSend`, `tunSwapPump`,
  `nextUdpTransportFd`, `gatewayGet`.
- Grants cross the boundary in exactly one direction: from the user, through
  `install_napplet` / `set_napplet_grant`, into the library. Nothing Kotlin
  passes at open time can widen them.
