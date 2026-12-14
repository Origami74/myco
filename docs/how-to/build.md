# Build Myco

How to build the Rust core and the Android APK. Myco builds for
**arm64-v8a** by default (other ABIs for 32-bit TV boxes, see §5) and
targets **minSdk 29** (Android 10): the BLE transport uses L2CAP
Connection-Oriented Channels, and `createL2capChannel` /
`listenUsingInsecureL2capChannel` exist only on API 29+. There is no emulator
target — BLE, Wi-Fi Aware and NFC need phones.

For what this build produces, see [concepts.md](../design/core/concepts.md)
and [architecture.md](../design/core/architecture.md).

---

## 1. Prerequisites

### Option A — Nix (recommended)

`flake.nix` at the repo root ships two dev shells:

```sh
nix develop            # host shell: Rust (+ aarch64-linux-android target), clippy,
                       # rustfmt, rust-analyzer, just, clang/libclang, dbus —
                       # enough for `just test` and `cargo fmt --check`
nix develop .#android  # the above + Android SDK (platforms 29 + 36, build-tools
                       # 35/36), NDK 26.1.10909125, cargo-ndk, JDK 17, Gradle, adb
```

The Android shell exports `ANDROID_HOME`, `ANDROID_SDK_ROOT`, `ANDROID_NDK_HOME`,
`ANDROID_NDK_ROOT` and `JAVA_HOME`, so no `local.properties` is needed. It also
sets `GRADLE_OPTS=-Dorg.gradle.project.android.aapt2FromMavenOverride=…`: without
it AGP downloads an `aapt2` that cannot run on NixOS.

Both shells export `LIBCLANG_PATH` (bindgen, via fips's `rustables` dependency)
and carry dbus, which fips's Linux BLE backend (bluer) needs to link
`libdbus-sys`. Both default `MYCO_FIPS_REPO_PATH` to `reference/fips` when that
checkout is present, warning when it is not (§4).

The flake deliberately has **no `packages` output** — `fips` is a gitignored
path dependency, so a hermetic build is impossible; the flake provides the
toolchain and cargo/Gradle drive the build — and **no udev rules** (`adb` needs
`programs.adb.enable = true` in the host NixOS config). It sets `allowUnfree`
and `android_sdk.accept_license` in its own nixpkgs import. Pins live at the top
of `flake.nix`; keep them in sync with `android/app/build.gradle.kts`.

### Option B — manual install

| Tool | Version | Notes |
| --- | --- | --- |
| Rust | stable | [rustup](https://rustup.rs) |
| Rust target | `aarch64-linux-android` | `rustup target add aarch64-linux-android` |
| `cargo-ndk` | latest | `cargo install cargo-ndk` |
| Android NDK | 26.1.10909125 | SDK Manager or Nix |
| Android SDK | `compileSdk` / `targetSdk` 36, platform 29 | SDK Manager |
| JDK | 17 | Gradle + AGP |
| Gradle | the `gradlew` wrapper | no global install |
| `just` | latest | optional; recipes below are one-liners anyway |
| `adb` | platform-tools | install + logcat |

```sh
export ANDROID_HOME="$HOME/Library/Android/sdk"          # macOS default
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/26.1.10909125"
export MYCO_FIPS_REPO_PATH="$PWD/reference/fips"         # §4
```

---

## 2. Repository layout

```
fips-pop/
  android/                    Kotlin / Compose app, WebViews, radios, VpnService
    app/build.gradle.kts      ABI list (myco.abis), minSdk 29, the buildRust task
    app/src/main/jniLibs/arm64-v8a/libmyco_core.so     (build output, gitignored)
  myco-core/                  the app crate and only cdylib: wiring, identity, node, JNI
  myco-napplet-runtime/       the napplet host (Android-free)
  nsite-deck/                 the nsite host (Android-free)
  myco-relay/                 embedded Nostr relay
  myco-blossom/               embedded Blossom store
  reference/fips/             LOCAL fips checkout — gitignored, required (§4)
  Cargo.toml                  the workspace; excludes reference/fips
  justfile                    test / build / install recipes
  flake.nix                   the toolchain
```

All five crates build into one `libmyco_core.so` behind one JNI surface —
a JSON reducer plus a few byte entry points
([ffi-surface.md](../reference/ffi-surface.md)). There is no UniFFI or
bindgen step.

---

## 3. Building

### Host — tests and checks (no Android toolchain)

```sh
just test                                     # cargo test, the default recipe
cargo test -p myco-core <name>                # one test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
just identity                                 # prints this host's device identity
```

Host `cargo test` runs every crate against in-memory seams. It never sees
`jni_abi.rs` or the radio bridges — those compile only for Android, so they are
verified by the cross-compile below. Neighborhood links, BLE, NFC and mesh behaviour
regress only on phones.

### Android — the APK

```sh
just build        # cd android && ./gradlew assembleDebug
just install      # build + adb -d install -r
```

`assembleDebug`'s `mergeDebugNativeLibs` depends on the Gradle task
**`buildRust`**, which runs

```sh
cargo ndk --target arm64-v8a --platform 29 --output-dir <jniLibs> \
  build --package myco-core --release [--features fips-multipath]
```

so one command cross-compiles the Rust and packages it. `./gradlew
:app:compileDebugKotlin` compiles the Kotlin alone, without the Rust build —
useful for a quick check of UI changes.

The standalone alternative, `just ndk-build`, runs the same `cargo ndk` line
directly into `jniLibs`. Don't combine it with `just build` in one go — that
compiles the Rust twice.

Required before a PR (per `CONTRIBUTING.md`): `cargo fmt --check`,
`cargo build`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and
`./gradlew assembleDebug` if you touched `android/`.

---

## 4. The `fips` dependency

Myco depends on the upstream [`fips`](https://github.com/jmcorgan/fips)
repository, checked out at `reference/fips` — a local, gitignored checkout.
Nothing builds without it.

fips is a workspace: the `fips-mesh` package (library `fips`) lives in
`crates/fips`, and the protocol core it brings, `fips-core`, in
`crates/fips-core`. Myco depends on `fips-mesh` by path:

```toml
# Cargo.toml (workspace)
fips = { package = "fips-mesh", path = "reference/fips/crates/fips", default-features = false }
exclude = ["reference/fips"]      # its own warnings, not ours; clippy skips it
```

A checkout from before the split (one crate at the root) no longer builds:
update it to a commit with `crates/`. Types that moved to `fips-core`
(`PeerIdentity`, `Ipv6Address`, `encode_nsec`) are reached as
`fips::fips_core::identity::…`, and the node is given its identity with
`Node::with_identity`, since fips's config no longer holds a key.

### Which branch

Build against **`feat/usb-transport`**, the branch selected by `FIPS_REF` in
`.github/workflows/ci.yml`. For a fresh checkout from the Myco repository root:

```sh
git clone --depth 1 --branch feat/usb-transport https://github.com/jmcorgan/fips.git reference/fips
```

This is a moving branch; use the same FIPS commit as the build being reproduced.

### `MYCO_FIPS_REPO_PATH` and the Gradle build

The Android build additionally reads `MYCO_FIPS_REPO_PATH` and emits a
`--config patch.crates-io.<package>.path="…"` override for the `cargo ndk` call
(`localFipsCargoConfigArgs()` in `build.gradle.kts`). The variable names the
fips repository; the build uses its `crates/fips` package (or the root, in a
checkout from before the split), with the package name read from that
`Cargo.toml`. fips is published as `fips-mesh` (crates.io's
`fips` is another crate); its library is still `fips`, which is why the
workspace depends on it as `fips = { package = "fips-mesh", path = … }`. It refuses to build if
the variable is set and does not point at a fips checkout. A `patch.crates-io`
build perturbs `Cargo.lock`; if it comes back dirty after an Android build,
`git checkout Cargo.lock`.

### Features that follow the checkout

What a newer fips branch adds is read when present and absent otherwise — the
`paths` array of `show_peers` needs no flag. The BLE transport's `role: backup`
needs fips's path roles (`TransportRole`), so it sits behind the
**`fips-multipath`** Cargo feature. `master` and `feat/usb-transport` both have
them; an older checkout does not. Gradle turns it on by itself when the checkout
has `TransportRole` (`mycoCoreFeatureArgs()`); a manual
`cargo ndk … build -p myco-core` wants `--features fips-multipath` added by hand.
`state.multipathCore` tells the radios which core they got.

### macOS dev build (host, not cross-compiled)

`cargo build -p myco-core --features ble-macos` builds a host core with the
CoreBluetooth `BleIo`, for an Android↔Mac test pair. Not needed for the phone.

---

## 5. ABIs and minSdk 29

`minSdk = 29` is locked (`android/app/build.gradle.kts`); the `buildRust`
task passes `--platform 29` to cargo-ndk.

APKs are `arm64-v8a` by default. Many Android TV boxes run a 32-bit userspace
on a 64-bit chip, so the ABI list is a property — `-Pmyco.abis=…` or
`MYCO_ABIS`, comma-separated — that drives both cargo-ndk and `abiFilters`:

```sh
./gradlew assembleDebug                                  # arm64-v8a
./gradlew assembleDebug -Pmyco.abis=armeabi-v7a          # a 32-bit TV
./gradlew assembleDebug -Pmyco.abis=arm64-v8a,armeabi-v7a
unzip -l android/app/build/outputs/apk/debug/app-debug.apk | grep '\.so$'
```

A 32-bit build needs a fips checkout that compiles for `armeabi-v7a`
([jmcorgan/fips#191](https://github.com/jmcorgan/fips/pull/191)).

### The `tv` build type

Debug Compose is several times slower than release, which on a weak TV is the
difference between usable and not. `assembleTv` builds release code (R8, not
debuggable) signed with the debug key, so it installs over a debug build on a
test device:

```sh
./gradlew assembleTv -Pmyco.abis=armeabi-v7a
adb install -r app/build/outputs/apk/tv/app-tv.apk
adb shell cmd package compile -m speed -f app.myco
```

---

## 6. Install and see it run

```sh
adb devices -l
adb -s <serial> install -r android/app/build/outputs/apk/debug/app-debug.apk
adb -s <serial> logcat | grep -E "myco|Napplet|Ble"
```

The Rust core logs through `paranoid-android` under the `myco` tag; the Dev tab
in the app shows the same peer diagnostics the logs do.

### Debug logs

The Rust core logs at INFO by default. For DEBUG, set the `debug.myco.log`
system property and restart the app — it is read once, at startup:

```sh
adb -s <serial> shell setprop debug.myco.log debug
adb -s <serial> shell am force-stop app.myco
```

The value is a `tracing` `EnvFilter` directive, so it can target one crate or
module, e.g. `info,fips=debug,myco_core::neighbor=debug` (92 bytes max).
Clear it with `setprop debug.myco.log ""`. The property does not survive a
reboot.

---

## 7. Release

`./gradlew assembleRelease` signs with `android/keystore.properties` (gitignored)
or the `MYCO_KEYSTORE_*` environment variables; with neither present the APK is
left unsigned. Publishing to GitHub Releases and Zapstore: [publish.md](./publish.md).
