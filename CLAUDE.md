# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Myco is an offline-first, peer-to-peer Android app for sharing **nsites** (static web apps published on Nostr) over a Bluetooth LE mesh — no internet, no app store. Kotlin/Compose shell on top of a single Rust native library (`libmyco_core.so`).

## Commands

```bash
just test        # host build + all Rust unit tests (default recipe; no Android toolchain needed)
cargo test -p myco-core <name>       # run a single test / filter by name
cargo fmt --check
cargo clippy --all-targets -- -D warnings
just identity    # host smoke check: prints device identity via myco-core example

just build       # debug APK (Gradle cross-compiles the Rust via the buildRust task)
just ndk-build   # standalone cargo-ndk cross-compile into jniLibs (don't combine with just build — double-compiles)
just install     # build + adb install -r
cd android && ./gradlew testDebugUnitTest   # Kotlin unit tests (app/src/test)
```

Required before opening a PR (per CONTRIBUTING.md): `cargo fmt --check`, `cargo build`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and `./gradlew assembleDebug` if you touched `android/`. Run your branch through the 13-criteria checklist in `PR-REVIEW.md`.

### The fips dependency

The workspace depends on `fips` (package `fips-mesh`, in the fips workspace's `crates/fips`) as a **git dependency on upstream github.com/jmcorgan/fips, branch `feat/usb-transport`**, pinned by `Cargo.lock`. A local checkout at `reference/fips` (gitignored) is for development only: patch it in with a gitignored `.cargo/config.toml` (`[patch."https://github.com/jmcorgan/fips.git"]`), or `MYCO_FIPS_REPO_PATH` for the Android build. A patched build rewrites `Cargo.lock`; never commit that. Details: `docs/how-to/build.md` §4.

### Android constraints

- **arm64-v8a by default**, no emulator target — BLE/L2CAP need physical devices. Other ABIs build via `-Pmyco.abis=…` / `MYCO_ABIS` (e.g. `armeabi-v7a` for 32-bit Android TV boxes); CI builds arm64 only, and a 32-bit build needs [jmcorgan/fips#191](https://github.com/jmcorgan/fips/pull/191).
- **minSdk 29** (LOCKED) — hard floor: L2CAP Connection-Oriented Channel APIs exist only on API 29+.
- Android builds need cargo-ndk, Android SDK + NDK, JDK 17, and the `aarch64-linux-android` Rust target.

## Architecture

Seven Rust crates build into the one `cdylib`, `libmyco_core.so`:

- **`fips-host`** — hosting a FIPS node inside an app, with no Myco types: the node's lifecycle (`node::NodeHost`: start, draining stop, one node at a time; Myco plugs in through `Hooks` in `myco-core/src/node_hooks.rs`), `.fips` names resolved and registered with the node before a dial (`names`, `connect`), the control-socket client (`control`), the userspace TCP/IP stack (`netstack`, smoltcp) that terminates the node's packets in process, so Myco needs no `VpnService`, and the system TUN for other apps (`tun`: bridge, native fd pump with a no-restart fd swap, `.fips` DNS sentinel, stateful inbound firewall). Headed to own the transports and shared-node detection, and to be extracted as a library; new FIPS plumbing goes here.

- **`myco-napplet-runtime`** — the napplet host: NIP-5D manifest, verified resolve, sessions and grants, one module per NAP.
- **`myco-core`** — the app crate and only cdylib. Owns device identity (one Nostr keypair, persisted on first launch), embeds the FIPS mesh node, and wires everything together: Tokio multi-thread runtime (`runtime.rs`), Myco's `fips_host::tun` bridge and the SOCKS exit behind it (`tun_bridge.rs`), BLE/Wi-Fi Aware/AP lane bridges, peer diagnostics, neighborhoods (`neighbor/`: links, the link service on :4873 — the only port open to other phones — scoped neighborhood traffic, and the update extensions `napplet-updates` / `nsite-updates` / `myco-release` that carry apps and updates between phones).
- **`nsite-deck`** — reusable, transport-agnostic nsite host: gateway (manifest → path → sha256 → serve), sync/import engine, propagator. Reaches the outside world only through four trait seams in `seams.rs`: `RelayBackend`, `BlobStore`, `PeerSource`, `FanoutSink`. It names no concrete relay, store, or radio — keep it that way.
- **`myco-relay`** — embedded NIP-01 relay implementing `RelayBackend` (ws on 127.0.0.1:4870, loopback only). Durable events (manifests, replaceable kinds, notes) live in rust-nostr's LMDB store (`nostr-lmdb`, indexed NIP-01 queries, replaceable/addressable and NIP-09 semantics applied by the database); events with a NIP-40 `expiration` (chat) are stored too and swept once expired; deliberately no relay framework in front of it. Holds only what the device **keeps**.
- **`myco-cache`** — the shell cache: a second `nostr-lmdb` + blob directory for everything that only passed through (query answers, pulls, mesh pushes, napplet blob fetches), held to a byte budget by segmented LRU. `myco-core/src/tiered.rs` reads relay+cache / Blossom+cache as one and decides which a write lands in.
- **`myco-blossom`** — embedded Blossom blob store implementing `BlobStore` (used in-process; served on no port). Content-addressed files named by sha256; verifies hash on write (atomic temp+rename), trusts the name on read.

### The FFI boundary

Kotlin ↔ Rust is a **JNI + JSON-over-strings Redux-style reducer**: `dispatch(actionJson) -> stateJson` over an opaque `jlong` handle, with a monotonic `rev` (`myco-core/src/jni_abi.rs` ↔ `android/.../core/NativeCore.kt`). There is no UniFFI/bindgen step. Actions live in `action.rs`, the state snapshot in `state.rs`. Kotlin owns UI, WebViews, the radios (BLE/NFC/Aware/AP), and the `VpnService`/TUN fd; Rust owns identity, the mesh node, and the content services.

`jni_abi.rs` compiles **only for Android** — host `cargo test` never sees it, so JNI glue is verified only by the cargo-ndk build. Conversely, many `myco-core` modules are Android-only consumers marked `#[cfg_attr(not(target_os = "android"), allow(dead_code))]`; host tests drive `AppRuntime` directly. The Rust talks to the running fips node via its Unix-domain **control socket** (`fips_host::control`) — the only way to read peer state or push a platform-discovered peer once the node's rx loop owns it.

### Android app (`android/app/src/main/java/app/myco/`)

Compose bottom-nav shell (`ui/MycoApp.kt`: Apps · Neighbors · Settings · Dev). Each installed nsite renders in its own chrome-less WebView activity (`NsiteActivity`). Radios are their own packages: `ble/`, `nfc/`, `aware/`, `ap/`; the Neighbors tab, invitations and joins in `neighbor/`; share links in `share/`; the reducer client in `core/`.

## Testing philosophy

Host `cargo test` uses in-memory mocks (`nsite-deck/src/testing.rs`: `MemRelay`, `MemBlobs`) and is necessary but **not sufficient** for neighborhood-link/BLE/NFC/mesh changes — those regress only on physical devices, usually two linked ones. When core logic can't be host-tested, say so in the PR and describe the manual on-device test. See `docs/how-to/run-two-device-demo.md`.

## Conventions

- Single-trunk: branch off `main`, PR back into `main`, squash WIP commits.
- One logical change per PR; no drive-by reformatting or out-of-footprint cleanups.
- Design-affecting changes update the matching `docs/design/` page; a NAP's design lives in a folder named for it, like its code (`docs/design/nap-neighbor/` ↔ `myco-core/src/neighbor/`, `myco-napplet-runtime/src/nap/neighbor/`); user-visible changes update `README.md`; release notes go in `CHANGELOG.md` under `[Unreleased]`.
- Many docs in `docs/design/` and `docs/how-to/` were written in forward-looking "proposal voice" before the code existed and mark items **TBD / open** — where a doc and the tree disagree, the tree (justfile, Cargo.toml, build.gradle.kts) is current. `docs/design/core/concepts.md` is the glossary; start there for terminology (npub/node_addr, `.fips` vs `.nsite`, Pillars of Propagation).
