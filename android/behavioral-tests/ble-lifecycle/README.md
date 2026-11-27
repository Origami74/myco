# BLE lifecycle initialization regression

This focused offline harness compiles the checked-out **production BleService and
BleRadio**, then runs them with real AndroidX 2.8.7 lifecycle classes under
Robolectric 4.14.1 (Android API 29). Assertions inspect the actual `ScanSettings`
passed by BleRadio to the shadow Bluetooth scanner, not source text or a model of
the radio. JNI/core, resource IDs, and the unrelated USB watcher are doubled.

Coverage:

- Background cold start (`CREATED`): an immediate scan inside `bleBridgeNew`
  must already request `SCAN_MODE_LOW_POWER`.
- Visible cold start (`STARTED`): the same native entry must request
  `SCAN_MODE_LOW_LATENCY`; stop/start transitions re-arm the real scan correctly,
  leaving exactly one active scan. Duplicate service starts do not rebuild it.
- Bluetooth off/on while backgrounded: real broadcasts/handler delays drive
  service teardown/rebuild, and the new radio must be low-power before native
  entry. Returning to the foreground restores low-latency discovery.

## Running

From the repository root, with populated local Gradle/Robolectric caches:

```sh
export CARGO_BUILD_JOBS=1
lock=/var/lib/hermes/workspace/.myco-heavy-build.lock
flock -n "$lock" python3 android/behavioral-tests/ble-lifecycle/run.py
# Run identical tests against the unchanged main service:
flock -n "$lock" python3 android/behavioral-tests/ble-lifecycle/run.py --service-ref HEAD
# Independently verify AndroidX observer replay semantics:
flock -n "$lock" bash android/behavioral-tests/ble-lifecycle/replay-probe.sh
```

On this host Python is available at
`/nix/store/7m6v6v6pyz5vyvi2c5g8kdsyhcawfqz1-hermes-agent-env/bin/python3.12`.
The scripts support `JAVA_HOME`, `GRADLE_USER_HOME`; `run.py` additionally supports
`ANDROID_JAR`. Their defaults describe this Nix host. They require cached Kotlin
2.2.0, AndroidX, JUnit, Robolectric dependencies and the API-29 instrumented Android
jar under `~/.m2/repository/org/robolectric/android-all-instrumented/`.
The harness gathers all cached versions in broad dependency groups rather than
resolving a pinned classpath; results are cache-dependent. The versions above
describe the cache used for this evidence, not portable dependency resolution.

Compilation and execution are sequential, each bounded to `-Xmx512m`; outputs are
temporary and removed. No Gradle/Cargo builds, downloads, native compilation,
installed APKs, commits or publication are involved. This is a standalone focused
harness, not automatically wired into the normal Gradle suite.

## Evidence

This advances existing draft `495e88acef90b15556f3424b82e90ff1b17eca12`,
not a separate proposal. The original evidence used main
`b0af23bc1f0e716d2e60bd2d06dc1609d9109304`. On 2026-11-27 the same
regression was rerun in an isolated worktree based on GitHub main
`f18b5eacf38776a214cbf3d7779fe2207580cbee` (verified with `git ls-remote`).
Tests were run and observed failing **before** applying the production change
on the new base:

```text
backgroundColdStartUsesLowPowerBeforeNativeBridgeCanScan:
  actual platform ScanSettings must match process visibility expected:<0> but was:<2>
backgroundAdapterRecoverySeedsNewRadioBeforeNativeScan:
  actual platform ScanSettings must match process visibility expected:<0> but was:<2>
FAILURES!!! Tests run: 3, Failures: 2
```

After seeding the mode before `bleBridgeNew`: `OK (3 tests)`.
A subsequent review rerun on the same main reproduced the identical two baseline
failures using `--service-ref f18b5eacf38776a214cbf3d7779fe2207580cbee`,
then `OK (3 tests)` against the preserved working patch and a passing replay
probe. No new implementation or test code was needed. Live root
`9344d47af9b9143767f653243bbbb1188b06e5cf2669eecc18680c658905c572`
remained draft with no revisions; this local update is still unpublished and
uncommitted. That rerun had 2.4 GiB workspace disk available (97% used),
3.9 GiB memory available, and effectively full swap. Fresh logs and source
comparison are retained locally in `review/ble-visibility/` (review evidence,
not part of the proposed source patch).
The independent lifecycle probe confirms registration at `CREATED` replays only
`onCreate`, whereas registration at `STARTED` replays `onCreate` and `onStart`.

The bridge double intentionally issues a synchronous scan at entry, exercising
the earliest time native code could use the exposed radio. This is conservative
ordering coverage, not a claim about actual native scheduling.

## Limitations

No physical Bluetooth controller, real JNI/core, on-device lifecycle timing,
power measurement, complete Android test suite or assembleDebug was exercised.
Full builds were deliberately avoided: the original run had only 1.8 GiB disk
availability (98% used), with swap essentially full. The refreshed run had
5.5 GiB workspace disk available and 3.8–3.9 GiB memory available, but only
195 MiB swap free. All focused runs were sequential under the shared
`/var/lib/hermes/workspace/.myco-heavy-build.lock`, with `CARGO_BUILD_JOBS=1`;
no Cargo or Gradle build was started. Device validation remains required before
merge or release; any published proposal must remain an explicitly unvalidated
draft. Harness scaffolding was reused from an existing local lifecycle
probe; the real-radio scan-settings regression was added in the original draft
and observed RED again here before editing production code.
