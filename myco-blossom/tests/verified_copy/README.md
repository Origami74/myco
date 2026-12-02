# Verified APK export focused tests

Run from the repository root:

```sh
CARGO_BUILD_JOBS=1 cargo test --manifest-path myco-blossom/tests/verified_copy/Cargo.toml -- --nocapture --test-threads=1
```

This independent Cargo workspace avoids the main workspace's local FIPS
checkout and large native dependency graph. `build.rs` extracts the **unchanged
function bodies** of `release_apk::export` and `FsBlobStore::copy_verified_to`
from the checkout, and includes `myco-blossom/src/verified_copy.rs` directly.
Only unrelated `Content`/store construction is substituted. The baseline
`BlobStore::get` adapter has the same filesystem full-buffer read behavior as
the real store, enabling a behavioral allocation RED against the original
export caller before any production changes.

The global allocator observes all heap allocation requests during the export
(including the blocking worker), after warming up the Tokio runtime. Keep
`--test-threads=1` so unrelated tests do not contaminate that measurement.
The limit is cumulative allocations below 256 KiB for a 2 MiB blob, not a
claim about total process RSS or battery usage. The production copy buffer is
32 KiB on the stack.

The Linux write-failure test uses a child process with `ulimit -f` and ignored
SIGXFSZ, forcing a real `write_all` error even when run as root. Unix tests
check existing temporary symlinks are skipped, a destination symlink is
replaced rather than followed, and exported files have mode 0600. Concurrent
exports may finish in any order but can only install a complete verified file.
The output directory is assumed app-controlled; hostile directory mutation
and power-loss durability are outside this API's guarantee.

These tests do not replace full workspace compilation, Android compilation,
or an installer/FileProvider check on a physical device. Keep Cargo.lock and
build artifacts out of the change (use an external CARGO_TARGET_DIR if desired).
