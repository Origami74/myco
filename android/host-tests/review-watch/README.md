# Review watcher host regression

Runs the **extracted production `NappletActivity.watchReview()` body and timing
constants** with real AndroidX `LifecycleRegistry`, `lifecycleScope`, and
`repeatOnLifecycle`. JUnit uses coroutine virtual time for Main, IO and uptime;
one test uses a real single-thread IO executor and latches to model a blocking
native snapshot crossing stop/start. Only the client, review model, clock,
publication property and dispatcher names are host seams.

```sh
python3 android/host-tests/review-watch/run.py --output evidence/review-watch/local
```

This bounded, offline runner requires Python 3, JDK 17+, and existing cached
Kotlin compiler 2.2.0, coroutines-core 1.8.0, AndroidX lifecycle 2.8.7,
arch-core 2.2.0, JUnit 4.13.2 and their supporting jars. It downloads/installs
nothing and runs neither Gradle nor Cargo. Missing dependencies fail with the
cache path and an actionable error; the required cache must already exist.

Portable configuration:

- `--java /path/to/java` selects an executable (or executable name on PATH).
  Otherwise use `$JAVA_HOME/bin/java`, then `java` on PATH when JAVA_HOME is unset.
- `--coroutines-test /path/to/kotlinx-coroutines-test-jvm-1.7.3.jar` supplies an
  existing jar. Without it, look for version 1.7.3 in the selected Gradle module
  cache. There is no fallback to another workspace or automatic download.
- `--gradle-home /path/to/gradle-user-home` defaults to `$GRADLE_USER_HOME`, or
  `~/.gradle` when unset. Module jars and transformed AndroidX `classes.jar`
  files must be present. Transforms are searched across cached Gradle versions,
  not a pinned Gradle version; matching paths are selected in sorted order.
- `--build-lock /path/to/shared.lock` defaults to
  `tempfile.gettempdir()/myco-heavy-build.lock`. The parent directory must exist.
  All heavy builds on a shared host must use the **same lock path**; pass the
  host's required lock explicitly rather than relying on the temporary default.

The runner holds the exclusive lock through compilation and all nine tests,
checks Linux `/proc/meminfo` for at least 350 MiB available memory, and refuses
to overlap an active Java, Kotlin, Cargo or Rust compiler. Java heap limits are
128 MiB for compilation and 64 MiB for tests. The safety guards require Linux,
`fcntl` and `ps`; portability here concerns tool/cache/lock locations, not OS APIs.

For a host with a shared heavy-build lock and a separately cached test jar:

```sh
CARGO_BUILD_JOBS=1 python3 android/host-tests/review-watch/run.py \
  --output evidence/review-watch/local \
  --java "$JAVA_HOME/bin/java" \
  --coroutines-test /path/to/kotlinx-coroutines-test-jvm-1.7.3.jar \
  --build-lock /path/to/shared-heavy-build.lock
```

`--output` remains required and contains the generated Kotlin source and classes.
`--source` accepts a separate Activity source copy for mutation checks; normal
runs always extract the worktree Activity.

Coverage: CREATED waits for STARTED; immediate initial/return refresh; 400 ms
cadence; no stopped reads; terminal disappearance never resurrects; original
appearance grace and seen state survive lifecycle restarts; repeated watch
replacement; added/error stays watched; explicit cancellation; destruction;
and stale blocking snapshots are discarded before serial restart.

Limitations: this is not a full Activity/Compose/WebView/JNI integration test,
Android app compilation, or a device/battery measurement. Dismiss/open are
represented by cancellation, not their actual UI handlers. A synchronous native
read already entered on IO cannot be interrupted: stopping discards its return,
and restarting waits for completion. Sessions, WebView warming, frame draining
and the core's background/pending-start polling are deliberately untouched.
