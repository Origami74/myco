# Local upload budget focused verification

Canonical test command (requires the complete Myco/FIPS workspace):

```sh
CARGO_BUILD_JOBS=1 cargo test -p myco-napplet-runtime nap::upload::budget_tests
```

On a constrained host, this std-only source harness compiles the **exact**
`LocalUploads`/`LocalWindow`/implementation block and constants from `upload.rs`,
the actual `NappletIdentity` definition and constructor from `session.rs`, and
`upload_budget_tests.rs`. There is no hand-copied quota implementation or mock
identity. Source hashes and the generated translation unit are saved in the
specified evidence directory. It uses Python 3 (stdlib only), `rustc`, and a
working C linker; no Cargo dependencies or independent lockfile are resolved.
The runner deliberately fails if its source anchors change.

```sh
CARGO_BUILD_JOBS=1 flock /var/lib/hermes/workspace/.myco-heavy-build.lock \
  python3 myco-napplet-runtime/tests/local_upload_budget/run.py /tmp/myco-upload-tests
```

Inspect memory and existing builds first. The runner itself does not acquire the
lock: on this shared host the caller must hold it across compilation/execution.

Coverage: exhausted checks allocate zero times, overflow refusal without mutex
poisoning, partial expiry, newest-match refund, unmatched refund, per-napplet
isolation, and concurrent attempts to exhaust one budget. Allocation counting is
thread-local and active only during the measured calls; assertions and fixture
construction are excluded. The test-only global allocator delegates to System.
Expiry fixtures adjust existing timestamps without sleeping, preserving byte
accounting. The running sum includes expired entries until lazy expiry removes
them, just as the original queue did. Refund remains newest-match and linear;
this patch does not change its concurrent equal-size attribution semantics.

**Limits:** this is not the canonical dependency graph. It does not exercise
`upload.upload`, dispatch/seams, async storage failure paths, shell integration,
Android/JNI, radios or actual battery use. Run the canonical build/test/Clippy
checks and app integration checks before merge. The overflow fixture exercises
the private quota boundary; ordinary upload requests are capped at 16 MiB
before charging. This patch leaves budget policy, scheduling, mesh
responsiveness and WebView warming unchanged. Avoiding string clones and
history-wide sums supports a local efficiency inference only.
