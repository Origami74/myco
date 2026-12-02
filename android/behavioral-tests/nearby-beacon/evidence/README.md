# NearbyBeacon focused verification — 2026-11-26

These are actual captured compiler/JUnit outputs, not reconstructed results.

- `baseline-10-tests.log`: candidate implementation with the original ten tests; **OK (10 tests)**.
- `candidate-12-tests.log`: adds replacement and shutdown during a read; **OK (12 tests)**.
- `candidate-12-tests-repeat.log`: independent repeat; **OK (12 tests)**.
- `pre-fix-regression.log`: same twelve tests with `NearbyBeacon.kt` taken from `HEAD` (revision in `preflight.log`), while retaining the candidate radio; **12 tests, 11 assertion failures**, exit 1 as expected. This is a mixed-source regression comparison, not a complete pristine-HEAD build. The new cases fail on the old implementation's missing immediate wake-up before reaching the interleaving hook; it is not an isolated mutation check of the in-flight window.
- `preflight.log`: timestamp, base revision, memory and filesystem availability before execution.

## Scope

The harness compiles the checked-out production `NearbyBeacon.kt` and `BleRadio.kt`, uses Robolectric Android API 29 and real lifecycle/looper behavior, and substitutes the JNI core client/bridge. The one-shot client hook changes the real radio after a read captures its result but before returning it. This exercises the event ordering deterministically without sleeps or native JNI execution; it is not a cross-thread stress test or physical BLE test.

Replacement checks an immediate fresh-secret read, stale-radio shutdown, and exactly one periodic read at each later interval. Shutdown checks an empty worker queue even after the returning read posts its timer, no foreground-triggered reads while stopped, and immediate recovery when another radio appears.

No production behavior was added during this follow-up; the existing candidate already passes both new cases. No Gradle/Rust builds or dependency downloads were attempted: workspace storage was nearly full and swap was exhausted. The focused harness completed safely using sequential `-Xmx512m` JVMs and temporary files under `/tmp`, with the shared heavy-build lock and `CARGO_BUILD_JOBS=1`. Full Android assembly and device testing remain unverified.

## Reproduction

Requires the populated Gradle/Robolectric caches and Java/Android SDK paths used by `run.py`.

```sh
flock -n /var/lib/hermes/workspace/.myco-heavy-build.lock \
  env CARGO_BUILD_JOBS=1 TMPDIR=/tmp \
  /nix/store/7m6v6v6pyz5vyvi2c5g8kdsyhcawfqz1-hermes-agent-env/bin/python3.12 \
  android/behavioral-tests/nearby-beacon/run.py
```

Append `--service-ref HEAD` for the expected failing pre-fix comparison (the option retains its original generic service name). Run from the worktree root. Preserve the pipeline's exit status with `set -o pipefail` when piping output to `tee`.

`CONTRIBUTING.md` requires release notes under `[Unreleased]`; `CHANGELOG.md` now records the candidate polling fix under `Fixed`. No commit or publication was performed.
