# AP advert lifecycle host regression tests

This narrow host suite compiles the **complete production `ApRadio.kt`**, not a
copy or a model of its retry logic. Kotlin boundary fakes stand in for Android
NSD, connectivity, the Handler queue, logging and the native core. The Handler
uses a virtual clock, and NSD listeners can be delivered before or after teardown.
No phone, networking, sleeping, Gradle, Cargo, SDK download or new dependency is
needed. The Kotlin compiler, standard library and coroutines must already be in
`$GRADLE_USER_HOME/caches/modules-2/files-2.1` (default `~/.gradle`).

Run from the repository root, with `JAVA_HOME` set to a JDK 17+ installation:

```sh
CARGO_BUILD_JOBS=1 flock /var/lib/hermes/workspace/.myco-heavy-build.lock \
  bash android/host-tests/ap-advert/run.sh
```

An optional list of test names selects individual cases. Compilation is capped
at 256 MiB heap, execution at 128 MiB, and generated classes live in a temporary
directory removed at exit. The fakes are outside Gradle source sets, so they
cannot shadow Android classes in the app or ordinary unit tests.

## Coverage

- Missing-identity retry stops on disable; the entry point also checks enabled.
- Queued callbacks from an old listener cannot affect the next registration.
- Late success does not report an obsolete advert as live.
- Identity, async failure and thrown-registration recovery preserve the 5s retry.
- Duplicate callbacks and rapid toggles do not accumulate retries.
- Disable/Wi-Fi loss cancel pending work; re-enable/reconnect resume immediately.
- TXT attributes, service type and port remain unchanged.

The first three tests were each run RED against the preceding implementation,
then GREEN after the corresponding production change. Additional characterization
cases verify preserved recovery behavior and teardown permutations.

## Boundaries

This is not Robolectric, an Android SDK compilation, or on-device NSD testing.
The fakes deliberately implement only the APIs this class uses; Android scheduling,
platform implementation bugs, UDP pinning and real advertisements are not tested.
It is a separately invoked low-resource regression suite, **not automatically
included in the existing Gradle test task**. Full Android build/tests remain a
pre-publication check when resources permit.
