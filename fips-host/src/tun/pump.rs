//! Native TUN pump: moves IPv6 packets between a TUN fd and the [`Bridge`]
//! without crossing into the platform's runtime per packet.
//!
//! Myco's VpnService used to pump the fd from two Kotlin threads, calling into
//! Rust once per packet, each call copying the packet byte by byte between
//! Java and Rust arrays. At ~10k packets/s over a USB link that cost ~55 µs
//! per packet delivered and ~75 µs per packet sent — the writer thread alone
//! was at 60% of a core. Now the platform hands over a duplicate of the fd
//! once ([`Pump::start`]) and two native threads read and write it directly,
//! through [`Bridge::send_packet`] and [`Bridge::next_packet`].
//!
//! The fd is non-blocking (Android `establish()`'s default). Closing it does
//! not wake a blocked reader, so each generation has a private cancellation
//! socket. The reader polls both descriptors indefinitely; stop closes the
//! socket's peer, waking the reader even if it has not entered poll yet. If
//! socket allocation fails, the reader falls back to a timed wait. The writer
//! keeps its queue timeout; receiver-lock contention and writing can delay
//! retirement beyond that timeout. Each thread releases its fd share on exit.
//!
//! [`Pump::swap`] moves the pump onto a new fd: the platform re-establishes
//! its tunnel to change routes or allowed apps, and hands over the new fd. The
//! old reader and writer are stopped and waited for, then a new pair starts on
//! the new fd. The bridge, its queue and the firewall's flows carry on, so
//! packets queued meanwhile are written to the new fd and apps' flows survive.
//! (After fips2go's `Pump::swap_fd`, github.com/fr34aky/fips2go.)

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Bridge;

/// Bridge receive timeout and fallback reader poll timeout, not a retirement
/// bound: acquiring the bridge receiver mutex can take additional time.
const POLL_MS: i32 = 250;

/// Read buffer. The TUN MTU is at most 1500; this leaves room.
const READ_BUF: usize = 4096;

#[cfg(test)]
static READ_WAITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    // Deterministic cancellation at a packet boundary, not a timed flood.
    static AFTER_READ: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
    // Pause a lifecycle caller before publication, without sleeping in workers.
    static BEFORE_PUBLISH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

/// Holds the next writer that takes a packet: it reports on the first
/// channel, then waits on the second. A writer that cannot stop, on demand.
#[cfg(test)]
#[allow(clippy::type_complexity)]
static WRITE_GATE: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>> =
    Mutex::new(None);

/// How long a write that finds the TUN queue full waits for room before the
/// packet is dropped, as a full TUN queue drops it anyway.
const WRITE_WAIT_MS: i32 = 50;

/// How long [`Pump::swap`] waits for the old reader and writer. They stop at
/// once unless a write is blocked; past this the swap fails, and the platform
/// falls back to stopping the pump and starting it on the new fd.
const SWAP_TIMEOUT: Duration = Duration::from_secs(2);

/// One generation's cancellation state. Closing the retained socket endpoint
/// produces persistent POLLHUP at the reader, with no blocking write or lost wake.
struct PumpStop {
    running: Arc<AtomicBool>,
    _wake: Option<UnixStream>,
    /// One message from each thread as it exits, after it let go of the fd.
    done: std::sync::mpsc::Receiver<()>,
}

/// Sends its thread's exit to [`PumpStop::done`] when dropped.
struct Done(std::sync::mpsc::Sender<()>);

impl Drop for Done {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Why [`Pump::swap`] did not move the pump.
#[derive(Debug, PartialEq, Eq)]
pub enum SwapError {
    /// The old reader or writer did not stop within the swap's timeout. The
    /// pump is stopped; start it on the new fd.
    Stuck,
}

impl std::fmt::Display for SwapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the TUN pump's old reader or writer did not stop for the swap")
    }
}

impl std::error::Error for SwapError {}

impl Drop for PumpStop {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        // `_wake` is closed after publishing the flag.
    }
}

/// Reads and writes one TUN fd at a time for a [`Bridge`]. See the
/// [module docs](self).
pub struct Pump {
    bridge: Bridge,
    running: Mutex<Option<PumpStop>>,
}

impl Pump {
    pub fn new(bridge: Bridge) -> Self {
        Self {
            bridge,
            running: Mutex::new(None),
        }
    }

    /// Start pumping `fd`, replacing any pump already running. Takes
    /// ownership: the descriptor is closed when both threads have stopped.
    pub fn start(&self, fd: OwnedFd) {
        // Serialize publication with stop/replacement, not thread retirement: no
        // joins or packet waits here that could block a lifecycle caller.
        let mut active = self.running.lock().unwrap_or_else(|e| e.into_inner());
        drop(active.take());
        *active = Some(self.spawn_generation(fd));
        self.bridge.set_attached(true);
        tracing::info!("native TUN pump started");
    }

    /// Move the pump onto `fd`, a new tunnel the platform established to
    /// replace the one being pumped, without a gap in the bridge: its queue,
    /// the firewall's flows and the node are untouched. Waits up to
    /// [`SWAP_TIMEOUT`] for the old reader and writer to stop; once this
    /// returns `Ok`, the old fd is no longer used and the caller may close
    /// it. With no pump running, starts one.
    ///
    /// On [`SwapError::Stuck`] the pump is left stopped, `fd` is closed, and
    /// the caller starts the pump afresh.
    pub fn swap(&self, fd: OwnedFd) -> Result<(), SwapError> {
        let mut active = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old) = active.take() {
            old.running.store(false, Ordering::Relaxed);
            // Closing it wakes the reader.
            drop(old._wake.take());
            // An empty packet wakes a writer waiting on the queue; writers skip it.
            self.bridge.push_local(Vec::new());
            let deadline = std::time::Instant::now() + SWAP_TIMEOUT;
            for _ in 0..2 {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if old.done.recv_timeout(left).is_err() {
                    self.bridge.set_attached(false);
                    tracing::warn!("TUN pump swap: the old reader or writer did not stop");
                    return Err(SwapError::Stuck);
                }
            }
        }
        *active = Some(self.spawn_generation(fd));
        self.bridge.set_attached(true);
        tracing::info!("native TUN pump moved to a new tunnel");
        Ok(())
    }

    /// Start a reader and a writer on `fd`.
    fn spawn_generation(&self, fd: OwnedFd) -> PumpStop {
        let (wake, cancel) = match UnixStream::pair() {
            Ok((wake, cancel)) => (Some(wake), Some(cancel)),
            Err(e) => {
                // Keep start and forwarding available under fd pressure; only
                // the idle optimization is unavailable.
                tracing::warn!(error = %e, "TUN reader cancellation unavailable; using timed wait");
                (None, None)
            }
        };
        let running = Arc::new(AtomicBool::new(true));
        let (done_tx, done) = std::sync::mpsc::channel();
        let fd = Arc::new(fd);
        spawn("fips-tun-read", {
            let (fd, running, bridge, done) = (
                Arc::clone(&fd),
                Arc::clone(&running),
                self.bridge.clone(),
                Done(done_tx.clone()),
            );
            move || {
                let _done = done;
                let fd = fd; // released before `_done` reports
                read_loop(&bridge, &fd, &running, cancel.as_ref());
            }
        });
        spawn("fips-tun-write", {
            let (fd, running, bridge, done) = (
                Arc::clone(&fd),
                Arc::clone(&running),
                self.bridge.clone(),
                Done(done_tx),
            );
            move || {
                let _done = done;
                let fd = fd;
                write_loop(&bridge, &fd, &running);
            }
        });
        #[cfg(test)]
        BEFORE_PUBLISH.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        PumpStop {
            running,
            _wake: wake,
            done,
        }
    }

    /// Stop the running pump, if any. Returns at once and wakes the reader. The
    /// writer keeps its queue timeout and the fallback reader its poll timeout;
    /// neither this call nor [`POLL_MS`] guarantees full descriptor retirement.
    pub fn stop(&self) {
        let mut active = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pump) = active.take() {
            drop(pump);
            self.bridge.set_attached(false);
            tracing::info!("native TUN pump stopping");
        }
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    match std::thread::Builder::new().name(name.into()).spawn(f) {
        Ok(thread) => {
            #[cfg(test)]
            tests::THREADS.lock().unwrap().push(thread);
            #[cfg(not(test))]
            drop(thread);
        }
        Err(e) => tracing::error!(thread = name, error = %e, "could not start TUN pump thread"),
    }
}

enum Ready {
    Yes,
    Timeout,
    /// The fd reported an error or hangup: the tunnel is gone.
    Gone,
}

fn wait(fd: RawFd, events: libc::c_short, timeout_ms: i32, cancel: Option<RawFd>) -> Ready {
    let mut pfds = [
        libc::pollfd {
            fd,
            events,
            revents: 0,
        },
        libc::pollfd {
            fd: cancel.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // Keep the writer/fallback syscall identical: poll one descriptor unless
    // the reader has a cancellation endpoint.
    let count = if cancel.is_some() { pfds.len() } else { 1 };
    // SAFETY: `count` is at most the number of initialized pollfd entries.
    let n = unsafe { libc::poll(pfds.as_mut_ptr(), count as libc::nfds_t, timeout_ms) };
    if n < 0 {
        return if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            Ready::Timeout
        } else {
            Ready::Gone
        };
    }
    if n == 0 {
        return Ready::Timeout;
    }
    // Cancellation wins even when the TUN is simultaneously readable.
    if pfds[1].revents != 0
        || pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
    {
        return Ready::Gone;
    }
    Ready::Yes
}

/// TUN → mesh: wait for packets, then read every one that is queued before
/// waiting again.
fn read_loop(bridge: &Bridge, fd: &OwnedFd, running: &AtomicBool, cancel: Option<&UnixStream>) {
    #[cfg(test)]
    let _exit = tests::ReadExit;
    let raw = fd.as_raw_fd();
    let mut buf = [0u8; READ_BUF];
    while running.load(Ordering::Relaxed) {
        #[cfg(test)]
        READ_WAITS.fetch_add(1, Ordering::Relaxed);
        match wait(
            raw,
            libc::POLLIN,
            if cancel.is_some() { -1 } else { POLL_MS },
            cancel.map(AsRawFd::as_raw_fd),
        ) {
            Ready::Timeout => continue,
            Ready::Gone => break,
            Ready::Yes => {}
        }
        // A busy TUN may never reach WouldBlock. Check cancellation per packet
        // so replacement cannot leave the old generation draining forever.
        while running.load(Ordering::Relaxed) {
            // SAFETY: reads at most `buf.len()` bytes into `buf`.
            let n = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                bridge.send_packet(buf[..n as usize].to_vec());
                #[cfg(test)]
                AFTER_READ.with(|hook| {
                    if let Some(hook) = hook.borrow_mut().as_mut() {
                        hook();
                    }
                });
                continue;
            }
            if n == 0 {
                return;
            }
            match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::WouldBlock => break,
                std::io::ErrorKind::Interrupted => continue,
                _ => return,
            }
        }
    }
}

/// Mesh → TUN: write each packet the node delivers. A packet taken off the
/// queue after this generation was retired is handed back to the bridge, for
/// the next writer to write first.
fn write_loop(bridge: &Bridge, fd: &OwnedFd, running: &AtomicBool) {
    let raw = fd.as_raw_fd();
    if let Some(packet) = bridge.take_held() {
        if !write_packet(raw, &packet) {
            return;
        }
    }
    while running.load(Ordering::Relaxed) {
        let Some(packet) = bridge.next_packet(Duration::from_millis(POLL_MS as u64)) else {
            continue;
        };
        if packet.is_empty() {
            continue; // a swap's wake-up
        }
        #[cfg(test)]
        if let Some((entered, release)) = WRITE_GATE.lock().unwrap().take() {
            let _ = entered.send(());
            let _ = release.recv();
        }
        if !running.load(Ordering::Relaxed) {
            bridge.hold(packet);
            return;
        }
        if !write_packet(raw, &packet) {
            return;
        }
    }
}

/// Write one packet. False when the tunnel is gone; a packet the TUN queue has
/// no room for after [`WRITE_WAIT_MS`] is dropped, which is all the kernel
/// would do with it.
fn write_packet(fd: RawFd, packet: &[u8]) -> bool {
    let mut waited = false;
    loop {
        // SAFETY: writes `packet.len()` bytes from `packet`.
        let n = unsafe { libc::write(fd, packet.as_ptr().cast(), packet.len()) };
        if n >= 0 {
            return true;
        }
        match std::io::Error::last_os_error().kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock if !waited => {
                waited = true;
                match wait(fd, libc::POLLOUT, WRITE_WAIT_MS, None) {
                    Ready::Gone => return false,
                    _ => continue,
                }
            }
            std::io::ErrorKind::WouldBlock => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    static READ_EXITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    pub(super) static THREADS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

    fn join_threads() {
        let threads = std::mem::take(&mut *THREADS.lock().unwrap());
        let mut panicked = false;
        for thread in threads {
            // Join every worker even if an earlier one panicked.
            panicked |= thread.join().is_err();
        }
        if !std::thread::panicking() {
            assert!(!panicked, "TUN worker panicked");
        }
    }

    /// Lives through all teardown, including unwinding. A broken cancellation
    /// path must fail the process rather than leave detached workers or hang CI.
    struct Watchdog(
        Option<std::sync::mpsc::Sender<()>>,
        Option<std::thread::JoinHandle<()>>,
    );

    impl Watchdog {
        fn new() -> Self {
            let (done, wait) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                if wait.recv_timeout(Duration::from_secs(15)).is_err() {
                    eprintln!("TUN regression test exceeded its 15-second watchdog");
                    std::process::abort();
                }
            });
            Self(Some(done), Some(thread))
        }
    }

    impl Drop for Watchdog {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
            let _ = self.1.take().unwrap().join();
        }
    }

    /// Serialises the tests that count reader waits and exits or collect
    /// worker threads, which are process-wide.
    static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    // Declare after TEST_LOCK so even panic teardown retires every generation
    // before another test starts counting. Watchdog drops last.
    struct PumpScope {
        bridge: Bridge,
        pump: Arc<Pump>,
        _watchdog: Watchdog,
    }

    impl PumpScope {
        fn new() -> Self {
            let bridge = Bridge::new(crate::tun::NoHooks);
            Self {
                pump: Arc::new(Pump::new(bridge.clone())),
                bridge,
                _watchdog: Watchdog::new(),
            }
        }
    }

    impl Drop for PumpScope {
        fn drop(&mut self) {
            self.pump.stop();
            join_threads();
        }
    }

    #[test]
    fn teardown_waits_for_every_writer() {
        let _watchdog = Watchdog::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _serial = runtime.block_on(TEST_LOCK.lock());
        let (release1, wait1) = std::sync::mpsc::channel();
        let (release2, wait2) = std::sync::mpsc::channel();
        THREADS.lock().unwrap().extend([
            std::thread::spawn(move || wait1.recv().unwrap()),
            std::thread::spawn(move || wait2.recv().unwrap()),
        ]);
        let (done, finished) = std::sync::mpsc::channel();
        let teardown = std::thread::spawn(move || {
            join_threads();
            done.send(()).unwrap();
        });
        let early = finished.recv_timeout(Duration::from_millis(30)).is_ok();
        release1.send(()).unwrap();
        let after_one = finished.recv_timeout(Duration::from_millis(30)).is_ok();
        release2.send(()).unwrap();
        teardown.join().unwrap();
        // Clean up even in the RED implementation, without orphaning workers.
        for thread in std::mem::take(&mut *THREADS.lock().unwrap()) {
            thread.join().unwrap();
        }
        assert!(!early, "teardown returned while both writers were blocked");
        assert!(
            !after_one,
            "teardown returned before the second writer exited"
        );
    }

    pub(super) struct ReadExit;
    impl Drop for ReadExit {
        fn drop(&mut self) {
            READ_EXITS.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn await_count(counter: &std::sync::atomic::AtomicUsize, target: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while counter.load(Ordering::Relaxed) < target {
            assert!(
                std::time::Instant::now() < deadline,
                "reader did not reach count {target}"
            );
            std::thread::yield_now();
        }
    }

    #[tokio::test]
    async fn stop_overlapping_start_retires_the_unpublished_reader() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let pump = &*scope.pump;
        pump.stop();
        join_threads();
        let exits = READ_EXITS.load(Ordering::Relaxed);
        let waits = READ_WAITS.load(Ordering::Relaxed);
        let (ours, peer) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let (entered, paused) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let starting = Arc::clone(&scope.pump);
        let starter = std::thread::spawn(move || {
            BEFORE_PUBLISH.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    entered.send(()).unwrap();
                    resume.recv().unwrap();
                }));
            });
            starting.start(ours.into());
        });
        paused.recv_timeout(Duration::from_secs(2)).unwrap();
        // The real reader is waiting, but its cancellation owner is not yet
        // published. Stop must not miss this in-flight generation.
        await_count(&READ_WAITS, waits + 1);
        let (attempted, attempting) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let stopping = Arc::clone(&scope.pump);
        let stopper = std::thread::spawn(move || {
            attempted.send(()).unwrap();
            stopping.stop();
            done.send(()).unwrap();
        });
        attempting.recv_timeout(Duration::from_secs(2)).unwrap();
        let returned_before_publication = finished.recv_timeout(Duration::from_millis(100)).is_ok();
        release.send(()).unwrap();
        starter.join().unwrap();
        stopper.join().unwrap();
        let left_running = pump.running.lock().unwrap().is_some();
        // Clean up even the split-lock counterfactual before asserting. Do not
        // let a failing regression leave workers using another test's bridge.
        pump.stop();
        join_threads();
        assert!(
            !returned_before_publication,
            "stop returned before the in-flight start published its reader"
        );
        assert!(
            !left_running,
            "overlapping stop left the new reader running"
        );
        assert_eq!(READ_EXITS.load(Ordering::Relaxed), exits + 1);
        assert!(peer.send(&mesh_packet(1)).is_err(), "TUN fd leaked");
    }

    // Linux datagram buffers and fd limits: macOS answers ENOBUFS early.
    #[cfg(target_os = "linux")]
    #[test]
    fn socket_allocation_failure_falls_back_to_forwarding_and_stop() {
        const CHILD: &str = "MYCO_TUN_READER_EMFILE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tun_pump::tests::socket_allocation_failure_falls_back_to_forwarding_and_stop",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .spawn()
                .unwrap();
            // The child also has a watchdog; bound the parent independently.
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "EMFILE child failed: {status}");
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "EMFILE child exceeded parent deadline"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            return;
        }
        let scope = PumpScope::new();
        let (bridge, pump) = (&scope.bridge, &*scope.pump);
        // RLIMIT_NOFILE is process-global: use a child so parallel tests and
        // their existing bridge threads cannot be affected.
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
        let (_in_tx, in_rx) = std::sync::mpsc::channel();
        bridge.install(out_tx, in_rx, 1143);
        let (ours, peer) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: valid pointers; only this child's soft limit is changed and
        // it is restored immediately after the allocation attempt.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        // Exhausted, not zero: the soft limit becomes the lowest free
        // descriptor, so allocating any new one fails with EMFILE while the
        // reader's one-descriptor poll stays legal. At zero, Linux's poll()
        // itself fails with EINVAL (nfds above RLIMIT_NOFILE) whenever the
        // reader polls before the limit is restored, and the reader takes the
        // tunnel for gone.
        // SAFETY: F_DUPFD on an fd we own returns a fresh descriptor, closed
        // at once; only its number is kept.
        let lowest_free = unsafe { libc::fcntl(ours.as_raw_fd(), libc::F_DUPFD, 0) };
        assert!(lowest_free >= 0);
        unsafe { libc::close(lowest_free) };
        let exhausted = libc::rlimit {
            rlim_cur: lowest_free as libc::rlim_t,
            ..limit
        };
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &exhausted) },
            0
        );
        pump.start(ours.into());
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        assert!(pump
            .running
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            ._wake
            .is_none());
        peer.send(&mesh_packet(4)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Ok(packet) = out_rx.try_recv() {
                assert_eq!(packet, mesh_packet(4));
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fallback did not forward"
            );
            std::thread::yield_now();
        }
        pump.stop();
        await_count(&READ_EXITS, 1);
        join_threads();
        assert!(
            peer.send(&mesh_packet(4)).is_err(),
            "fallback leaked the TUN fd"
        );
        pump.stop();
    }

    #[test]
    fn cancellation_before_poll_wins_over_ready_packets() {
        let _watchdog = Watchdog::new();
        let (ours, peer) = UnixDatagram::pair().unwrap();
        peer.send(&mesh_packet(1)).unwrap();
        let (wake, cancel) = UnixStream::pair().unwrap();
        drop(wake);
        let before = std::time::Instant::now();
        assert!(matches!(
            wait(ours.as_raw_fd(), libc::POLLIN, -1, Some(cancel.as_raw_fd())),
            Ready::Gone
        ));
        assert!(before.elapsed() < Duration::from_millis(100));
    }

    #[tokio::test]
    async fn idle_reader_cancels_promptly_without_waiting_for_the_writer() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let pump = &*scope.pump;
        let (ours, _peer) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let waits = READ_WAITS.load(Ordering::Relaxed);
        let exits = READ_EXITS.load(Ordering::Relaxed);
        pump.start(ours.into());
        await_count(&READ_WAITS, waits + 1);
        let before = std::time::Instant::now();
        pump.stop();
        await_count(&READ_EXITS, exits + 1);
        let elapsed = before.elapsed();
        join_threads();
        assert!(
            elapsed < Duration::from_millis(100),
            "reader cancellation took {elapsed:?}"
        );
        println!("idle reader cancellation: {elapsed:?}");
    }

    // Linux datagram buffers and fd limits: macOS answers ENOBUFS early.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn queued_burst_is_drained_in_order_with_one_poll() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let (bridge, pump) = (&scope.bridge, &*scope.pump);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(256);
        let (_in_tx, in_rx) = std::sync::mpsc::channel();
        bridge.install(out_tx, in_rx, 1143);
        let (ours, peer) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        for tag in 0..128 {
            peer.send(&mesh_packet(tag)).unwrap();
        }
        let (wake, cancel) = UnixStream::pair().unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let stop = PumpStop {
            running: running.clone(),
            _wake: Some(wake),
            done: std::sync::mpsc::channel().1,
        };
        let initial = READ_WAITS.load(Ordering::Relaxed);
        let bridge = bridge.clone();
        let reader = std::thread::spawn(move || {
            let mut count = 0;
            let mut stop = Some(stop);
            AFTER_READ.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    count += 1;
                    if count == 128 {
                        drop(stop.take());
                    }
                }))
            });
            read_loop(&bridge, &ours.into(), &running, Some(&cancel));
        });
        THREADS.lock().unwrap().push(reader);
        join_threads();
        for tag in 0..128 {
            assert_eq!(out_rx.try_recv().unwrap(), mesh_packet(tag));
        }
        assert_eq!(
            READ_WAITS.load(Ordering::Relaxed) - initial,
            1,
            "do not poll per packet"
        );
    }

    // Linux datagram buffers and fd limits: macOS answers ENOBUFS early.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn repeated_restarts_retire_the_reader_under_continuous_load() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let (bridge, pump) = (&scope.bridge, &*scope.pump);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(65536);
        let (_in_tx, in_rx) = std::sync::mpsc::channel();
        bridge.install(out_tx, in_rx, 1143);
        let mut worst = Duration::ZERO;
        let mut received = 0;
        for _ in 0..12 {
            let (ours, peer) = UnixDatagram::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            peer.set_nonblocking(true).unwrap();
            pump.start(ours.into());
            let feeding = Arc::new(AtomicBool::new(true));
            let sender = {
                let feeding = feeding.clone();
                std::thread::spawn(move || {
                    let packet = mesh_packet(1);
                    while feeding.load(Ordering::Relaxed) {
                        match peer.send(&packet) {
                            Ok(_) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::yield_now()
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            // Receive real traffic before replacing; keep feeding the old TUN
            // until its reader has exited, so load cannot hide cancellation.
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            for _ in 0..1000 {
                while out_rx.try_recv().is_err() {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::yield_now();
                }
                received += 1;
            }
            let exits = READ_EXITS.load(Ordering::Relaxed);
            let (new, peer) = UnixDatagram::pair().unwrap();
            new.set_nonblocking(true).unwrap();
            let before = std::time::Instant::now();
            pump.start(new.into());
            await_count(&READ_EXITS, exits + 1);
            worst = worst.max(before.elapsed());
            feeding.store(false, Ordering::Relaxed);
            sender.join().unwrap();
            while out_rx.try_recv().is_ok() {}
            peer.send(&mesh_packet(9)).unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                mesh_packet(9)
            );
            pump.stop();
            await_count(&READ_EXITS, exits + 2);
            join_threads();
        }
        assert!(
            worst < Duration::from_millis(100),
            "loaded replacement took {worst:?}"
        );
        println!(
            "12 loaded restarts, {received} packets consumed, worst reader retirement: {worst:?}"
        );
    }

    #[tokio::test]
    async fn idle_reader_has_no_periodic_wakeups() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let pump = &*scope.pump;
        pump.stop();
        join_threads();
        READ_WAITS.store(0, Ordering::Relaxed);
        let (ours, _peer) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        pump.start(ours.into());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while READ_WAITS.load(Ordering::Relaxed) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "reader never entered wait"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(3 * POLL_MS as u64));
        let waits = READ_WAITS.load(Ordering::Relaxed);
        pump.stop();
        join_threads();
        assert_eq!(
            waits, 1,
            "idle reader must stay in its first wait until cancellation"
        );
    }

    #[tokio::test]
    async fn cancellation_stops_a_reader_before_draining_the_remaining_queue() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let bridge = &scope.bridge;
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
        let (_in_tx, in_rx) = std::sync::mpsc::channel();
        bridge.install(out_tx, in_rx, 1143);
        let (ours, peer) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        for tag in 1..=8 {
            peer.send(&mesh_packet(tag)).unwrap();
        }
        let (wake, cancel) = UnixStream::pair().unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let stop = PumpStop {
            running: running.clone(),
            _wake: Some(wake),
            done: std::sync::mpsc::channel().1,
        };
        let bridge = bridge.clone();
        let reader = std::thread::spawn(move || {
            let mut stop = Some(stop);
            AFTER_READ.with(|hook| *hook.borrow_mut() = Some(Box::new(move || drop(stop.take()))));
            read_loop(&bridge, &ours.into(), &running, Some(&cancel));
        });
        THREADS.lock().unwrap().push(reader);
        join_threads();
        assert_eq!(out_rx.try_recv().unwrap(), mesh_packet(1));
        assert!(
            out_rx.try_recv().is_err(),
            "cancelled reader drained packets after stop"
        );
    }

    /// UDP from `[::]:0` to `[fd00::]:0`, tagged in its last byte.
    fn mesh_packet(tag: u8) -> Vec<u8> {
        let mut p = vec![0u8; 60];
        p[0] = 0x60; // IPv6
        p[6] = 17; // UDP
        p[24] = 0xfd; // dst in fd00::/8
        p[59] = tag;
        p
    }

    /// `packet` coming back: addresses and ports swapped.
    fn reply_to(packet: &[u8]) -> Vec<u8> {
        let mut p = packet.to_vec();
        p[8..24].copy_from_slice(&packet[24..40]);
        p[24..40].copy_from_slice(&packet[8..24]);
        p[40..42].copy_from_slice(&packet[42..44]);
        p[42..44].copy_from_slice(&packet[40..42]);
        p
    }

    /// One test drives both directions, a restart, and a stop.
    #[tokio::test]
    async fn packets_cross_both_ways_and_a_restart_releases_the_old_tunnel() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let (bridge, pump) = (&scope.bridge, &*scope.pump);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        bridge.install(out_tx, in_rx, 1143);

        // A datagram socket pair keeps packet boundaries, like a TUN fd.
        let (ours, theirs) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        pump.start(OwnedFd::from(ours));

        // TUN → mesh, several queued at once.
        for tag in 1..=3 {
            theirs.send(&mesh_packet(tag)).unwrap();
        }
        for tag in 1..=3 {
            let got = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(got[59], tag);
        }

        // Mesh → TUN: an answer to the flow sent above.
        let reply = reply_to(&mesh_packet(9));
        in_tx.send(reply.clone()).unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 128];
        let n = theirs.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], &reply[..]);

        // A restart: the new tunnel carries traffic, and the old pump lets its
        // descriptor go (its far end sees the peer gone).
        let (ours2, theirs2) = UnixDatagram::pair().unwrap();
        ours2.set_nonblocking(true).unwrap();
        pump.start(OwnedFd::from(ours2));
        theirs2.send(&mesh_packet(5)).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got[59], 5);
        // Join exactly the retired generation; the replacement is still live.
        let old: Vec<_> = THREADS.lock().unwrap().drain(..2).collect();
        for thread in old {
            thread.join().unwrap();
        }
        assert!(
            theirs.send(&mesh_packet(1)).is_err(),
            "the old pump should have closed its descriptor"
        );

        pump.stop();
        // Observe retirement, not an assumed timeout, before releasing TEST_LOCK.
        join_threads();
    }

    /// Receive one datagram on `far`, the platform's end of a tunnel.
    fn recv_on(far: &UnixDatagram) -> Vec<u8> {
        far.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 128];
        let n = far.recv(&mut buf).unwrap();
        buf[..n].to_vec()
    }

    /// A swap moves both directions to the new tunnel, lets go of the old fd
    /// before it returns, and keeps the flows the firewall knows: an answer to
    /// a flow opened through the old tunnel arrives on the new one.
    #[tokio::test]
    async fn a_swap_moves_traffic_to_the_new_tunnel_and_keeps_flows() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let (bridge, pump) = (&scope.bridge, &*scope.pump);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        bridge.install(out_tx, in_rx, 1143);

        let (old, old_far) = UnixDatagram::pair().unwrap();
        old.set_nonblocking(true).unwrap();
        pump.start(OwnedFd::from(old));
        old_far.send(&mesh_packet(1)).unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sent, mesh_packet(1));

        let (new, new_far) = UnixDatagram::pair().unwrap();
        new.set_nonblocking(true).unwrap();
        assert_eq!(pump.swap(OwnedFd::from(new)), Ok(()));
        // Both old threads are gone and the old fd with them, already.
        assert!(
            old_far.send(&mesh_packet(2)).is_err(),
            "the old tunnel's fd outlived the swap"
        );
        assert!(bridge.inner.attached.load(Ordering::Relaxed));

        let reply = reply_to(&mesh_packet(1));
        in_tx.send(reply.clone()).unwrap();
        assert_eq!(recv_on(&new_far), reply);
        new_far.send(&mesh_packet(3)).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, mesh_packet(3));

        pump.stop();
        join_threads();
    }

    /// Swapping with nothing running is a start.
    #[tokio::test]
    async fn a_swap_with_no_pump_starts_one() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let (bridge, pump) = (&scope.bridge, &*scope.pump);
        let (ours, far) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        assert_eq!(pump.swap(OwnedFd::from(ours)), Ok(()));
        bridge.push_local(mesh_packet(4));
        assert_eq!(recv_on(&far), mesh_packet(4));
        pump.stop();
        join_threads();
    }

    /// A packet a retired writer took off the queue is the next writer's
    /// first; the empty wake-up a swap queues is never written.
    #[tokio::test]
    async fn a_held_packet_is_written_first_and_wake_ups_never() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let (bridge, pump) = (&scope.bridge, &*scope.pump);
        bridge.hold(mesh_packet(5));
        bridge.push_local(Vec::new());
        bridge.push_local(mesh_packet(6));
        let (ours, far) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        pump.start(OwnedFd::from(ours));
        assert_eq!(recv_on(&far), mesh_packet(5));
        assert_eq!(recv_on(&far), mesh_packet(6));
        pump.stop();
        join_threads();
    }

    /// A writer that cannot stop fails the swap within its timeout, leaving
    /// the pump stopped for the platform to start afresh.
    #[tokio::test]
    async fn a_swap_whose_writer_is_stuck_fails_and_leaves_the_pump_stopped() {
        let _serial = TEST_LOCK.lock().await;
        let scope = PumpScope::new();
        let (bridge, pump) = (&scope.bridge, &*scope.pump);
        let (old, old_far) = UnixDatagram::pair().unwrap();
        old.set_nonblocking(true).unwrap();
        pump.start(OwnedFd::from(old));
        // Hold the writer with a packet in hand.
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        *WRITE_GATE.lock().unwrap() = Some((entered_tx, release_rx));
        bridge.push_local(mesh_packet(1));
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        let (new, new_far) = UnixDatagram::pair().unwrap();
        new.set_nonblocking(true).unwrap();
        let before = std::time::Instant::now();
        assert_eq!(pump.swap(OwnedFd::from(new)), Err(SwapError::Stuck));
        let took = before.elapsed();
        drop(release);
        assert!(
            took >= SWAP_TIMEOUT && took < SWAP_TIMEOUT + Duration::from_secs(1),
            "{took:?}"
        );
        assert!(pump.running.lock().unwrap().is_none());
        assert!(!bridge.inner.attached.load(Ordering::Relaxed));
        assert!(new_far.send(&mesh_packet(1)).is_err(), "the new fd leaked");
        // Released, the retired writer hands its packet back rather than
        // writing it to the old tunnel.
        join_threads();
        assert_eq!(bridge.take_held(), Some(mesh_packet(1)));
        old_far.set_nonblocking(true).unwrap();
        assert!(old_far.recv(&mut [0u8; 128]).is_err());
    }
}
