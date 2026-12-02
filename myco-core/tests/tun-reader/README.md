# Native TUN reader host tests

This standalone workspace includes `src/tun_pump.rs` and `src/tun_bridge.rs`
**directly from production**, including their unit tests. It needs only libc,
Tokio, and tracing, not the FIPS checkout, Android SDK, or the full Myco graph.
DNS handling, mesh-stack claims, SOCKS exit delivery, and FIPS MSS clamping are
stubbed. The real poll/read/write loops, cancellation descriptors, global bridge
queues, and start/stop/replacement paths run against Unix datagram socket pairs.

```sh
flock /var/lib/hermes/workspace/.myco-heavy-build.lock env CARGO_BUILD_JOBS=1 cargo test --offline --locked --manifest-path myco-core/tests/tun-reader/Cargo.toml -- --nocapture
```

Coverage includes no periodic idle-reader wakeups; idle cancellation; cancellation
before poll with simultaneous packet readiness; deterministic cancellation at a
packet boundary; a 128-packet ordered burst in one poll; 12 continuous-load
restarts with a live replacement packet each time; overlapping start/stop at the
pre-publication boundary; EMFILE allocation failure in an isolated subprocess;
and the existing bridge/bidirectional pump tests. The overlapping lifecycle test
pauses a real start after spawning its workers, starts stop on another thread,
and verifies stop cannot return before publication or leave that reader running.
It joins both lifecycle callers and all pump workers and checks descriptor release.
Its 100 ms non-completion window is a host concurrency smoke check, not a
scheduler-independent proof of every interleaving.
Latency assertions allow 100 ms (versus the old 250 ms polling interval); they
are host smoke bounds, not Android scheduling guarantees. The writer deliberately
retains its old queue timeout, which is not a retirement bound: receiver-mutex
contention and writes can extend it. Test-only handles join every spawned pump
reader and writer before handing shared bridge state to the next test, including
during panic unwinding. A two-blocked-writer regression verifies teardown waits
for both completions. The only 750 ms sleep is the idle observation window, not
a teardown barrier. Potentially blocking tests and their teardown have a 15-second
process-aborting watchdog; EMFILE runs in its own watchdog-protected child with a
20-second parent polling deadline. Watchdog failure aborts the test process to
avoid releasing shared state with surviving workers. Disable core dumps in
constrained environments (`ulimit -c 0`).

The idle cancellation test observes entry toward poll, not proof that the kernel
had already blocked. Loaded restart counts are traffic smoke evidence, not proof
of uninterrupted readiness, throughput or loss rate. Mesh-to-TUN generation
ownership remains an existing writer limitation and is not fixed by this change.

This harness does **not** replace full workspace build/test/clippy, JNI/NDK
compilation, or real-device VPN/WebView/mesh responsiveness and throughput tests.
The one-poll burst test guards batching, not a matched-device bandwidth claim.

## Implementation validation (2026-11-26)

Base: `52bb30b3fded34caab2f2b28fd7c97c12b99969a` (PR180 head verified via
`git ls-remote https://github.com/Origami74/myco.git refs/pull/180/head`).

Two original behavior-first cycles were observed (not a claim that every later
test addition had an independently observed RED):

1. Idle test before implementation: FAILED, actual wait count **3**, expected
   **1**. After cancellation sockets/indefinite reader wait: PASSED.
2. Packet-boundary cancellation test before drain-loop change: FAILED,
   **cancelled reader drained packets after stop**. After checking the flag
   between packets: PASSED, with the full initial four-test suite.

Subsequent full harness run: **9 passed, 0 failed**. Example host observations:
idle cancellation 27.457 µs; 12 loaded restarts, 12,000 consumed packets, worst
reader retirement 283.064 µs. These observations are not device benchmarks.

All Cargo executions used `CARGO_BUILD_JOBS=1` under the shared
`/var/lib/hermes/workspace/.myco-heavy-build.lock`, with active-builder, memory,
and disk inspection before launch. No lock was held while coding. The new
worktree has no `reference/fips` checkout and initially had about 2 GB free disk;
the harness target used 112 MB after test and clippy builds. Full workspace and
Android builds were not attempted. Final formatted-source verification passed
three consecutive full runs (9 tests each); standalone all-target clippy with
`-D warnings`, rustfmt check, and `git diff --check` also passed. Clippy initially
hit split Nix toolchain/sysroot and linker-path errors; it passed after selecting
the installed 1.98.1 std sysroot and GCC wrapper explicitly.

## Review-blocker follow-up

The teardown helper's initial no-op implementation was exercised with two workers
blocked on independent completion channels: **1 failed**, reporting `teardown
returned while both writers were blocked`. Joining all handles made the full
real-source harness pass **10 tests**. A temporary counterfactual left both poll
sources unreadable: the cancellation test emitted `TUN regression test exceeded
its 15-second watchdog` and exited via **SIGABRT**, rather than hanging. That
mutation was removed before final verification. These are test-infrastructure
checks, not a fix for the existing writer-generation delivery limitation.

Old prototypes were assessed, not transplanted. The broader committed TUN
prototype (`acf087a`) changed writer waits, bridge queues, JNI and service failure
handling. The old reader-only worktree changed `start` to return `Result` and
propagated startup failures through JNI/service contracts. This implementation
instead preserves those APIs and falls back to the existing timed reader on
socket allocation failure, with a real EMFILE regression test.
