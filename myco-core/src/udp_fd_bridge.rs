//! Process-global bridge for the node's UDP transport raw fds (from
//! [`fips::Node::enable_app_owned_udp_fd`]) — lets the Android side pin each
//! socket to a specific `android.net.Network` (infrastructure Wi-Fi for the
//! `!FIPS`/LAN lane, a Wi-Fi Aware NDP for the Aware lane) via
//! `Network.bindSocket`.
//!
//! Platform-pushed peers live on networks that never pass internet validation,
//! so without an explicit bind the Noise handshake's replies can be lost to
//! routing rules that favour a competing validated default network (e.g.
//! cellular) — the send succeeds locally, but nothing ever comes back.
//!
//! # Why this is keyed by instance
//!
//! The node runs one UDP transport per lane (`runtime.rs`'s `"lan"` and
//! `"aware"` instances), so the seam delivers **two** fds. `Network.bindSocket`
//! is exclusive: a socket marked with the Wi-Fi netid cannot reach a Wi-Fi
//! Aware peer, whose NDP is a separate network with its own routing table, and
//! vice versa. Handing the wrong descriptor to a radio is therefore not a
//! cosmetic mix-up — it is exactly the bug this change fixes.
//!
//! Arrival order cannot be used to tell them apart: fips builds transports by
//! iterating a `HashMap`, so the order is arbitrary and may differ run to run.
//! Instead fips labels every delivery with the configured instance name
//! ([`fips::AppOwnedUdpSocket`]), and this module files each one under that
//! name. A radio asks for its own instance and can only ever receive that
//! instance's descriptor; a lane whose socket failed to bind gets `-1` rather
//! than a neighbour's fd.
//!
//! # Why a versioned latch and not a queue
//!
//! A queue serves a consumer that outlives every producer. These consumers do
//! not: `AwareRadio` is created and destroyed each time the user toggles the
//! Wi-Fi Aware lane, while the node — and its sockets — carry on running. A
//! radio started after its socket was announced must still be able to learn it,
//! so the latest descriptor per lane is *retained*, with a version that
//! increments on each new one. A caller passes back the version it last saw and
//! blocks only for something newer.
//!
//! # Withdrawal
//!
//! When the node stops, every lane is re-announced as `-1` under a new version
//! ([`withdraw_all`]), so a radio forgets the number before the socket behind
//! it is closed and the kernel can hand that number to something else.

use std::collections::HashMap;
use std::os::unix::io::RawFd;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use fips::AppOwnedUdpSocket;

/// The retained descriptor for one lane.
///
/// `fd` is `-1` once the socket has been withdrawn. `version` starts at 0,
/// meaning "no socket announced yet", and increments on every announcement or
/// withdrawal — including a re-announcement of the same fd number,
/// which a node rebuild can easily produce and which still needs re-binding
/// because the socket behind the number is a new one.
#[derive(Clone, Copy)]
struct Announced {
    version: u64,
    fd: RawFd,
}

#[derive(Default)]
struct Lane {
    state: Mutex<Option<Announced>>,
    changed: Condvar,
}

impl Lane {
    fn announce(&self, fd: RawFd) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let version = state.map_or(0, |a| a.version) + 1;
        *state = Some(Announced { version, fd });
        self.changed.notify_all();
    }

    /// Re-announce this lane as having no socket. A no-op for a lane that never
    /// had one or is already withdrawn, so a repeated withdrawal does not make
    /// every radio wake for nothing.
    fn withdraw(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = state.filter(|a| a.fd >= 0) {
            *state = Some(Announced {
                version: a.version + 1,
                fd: -1,
            });
            self.changed.notify_all();
        }
    }

    /// Block until this lane's version exceeds `since_version`, or `timeout`
    /// elapses. Returns the retained descriptor, or `None` on timeout.
    fn wait(&self, since_version: u64, timeout: Duration) -> Option<Announced> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |s| {
                s.is_none_or(|a| a.version <= since_version)
            })
            .unwrap_or_else(|e| e.into_inner());
        state.filter(|a| a.version > since_version)
    }
}

type Lanes = Mutex<HashMap<String, Arc<Lane>>>;

static LANES: OnceLock<Lanes> = OnceLock::new();

/// Serializes install/withdrawal with validation and publication. Lock order:
/// generation -> registry -> lane. Never held across receiver waits.
static GENERATION: Mutex<u64> = Mutex::new(0);

/// Idle reap interval for superseded workers. Delivery and producer disconnect
/// wake immediately. Silent superseded workers may linger this long plus
/// scheduling delay; rapid installs can temporarily accumulate workers.
const FANOUT_POLL: Duration = Duration::from_secs(4);

fn lanes() -> &'static Lanes {
    LANES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lane(instance: &str) -> Arc<Lane> {
    let mut map = lanes().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(map.entry(instance.to_string()).or_default())
}

/// Install the node's socket-notification receiver, replacing any prior install
/// (the node is rebuilt on a mesh off→on cycle, yielding a fresh channel and
/// fresh descriptors).
///
/// Spawns a small fan-out thread that owns the receiver and files each arriving
/// descriptor under its instance name. A thread rather than draining inside
/// [`next_fd`] because there are two independent consumers — one per Kotlin
/// radio, each on its own `HandlerThread` — and a shared single-consumer
/// channel would let either swallow the other's announcement.
pub fn install(receiver: Receiver<AppOwnedUdpSocket>) {
    let generation = {
        let mut current = GENERATION.lock().unwrap_or_else(|e| e.into_inner());
        *current += 1;
        *current
    };
    std::thread::Builder::new()
        .name("myco-udp-fd-fanout".to_string())
        .spawn(move || fan_out(receiver, generation))
        .expect("spawning the UDP fd fan-out thread");
}

fn fan_out(receiver: Receiver<AppOwnedUdpSocket>, generation: u64) {
    loop {
        if *GENERATION.lock().unwrap_or_else(|e| e.into_inner()) != generation {
            return; // superseded by a newer node
        }
        match receiver.recv_timeout(FANOUT_POLL) {
            Ok(socket) => {
                #[cfg(test)]
                tests::pause_at("received", &socket);
                // Hold the gate until publication completes. Otherwise a
                // withdrawal between validation and announce resurrects an fd.
                let current = GENERATION.lock().unwrap_or_else(|e| e.into_inner());
                if *current != generation {
                    return;
                }
                #[cfg(test)]
                tests::pause_at("validated", &socket);
                // A `Single` UDP config has no instance name; Myco's own config
                // never produces one, but the seam allows it, so give it a key
                // of its own rather than silently filing it under a lane.
                let instance = socket.instance.unwrap_or_default();
                tracing::info!(
                    instance = %instance,
                    fd = socket.fd,
                    "UDP transport socket available to bind"
                );
                lane(&instance).announce(socket.fd);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Withdraw every lane's descriptor: the node that owns them is stopping.
///
/// A radio waiting in [`next_fd`] is handed `-1` under a new version and must
/// drop the number it holds — the socket behind it is about to close.
/// Invalidates the current fan-out generation as well: queued or in-flight
/// notifications cannot resurrect a withdrawn descriptor. A subsequent node
/// must call [`install`] with its fresh receiver before publishing again.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn withdraw_all() {
    let mut current = GENERATION.lock().unwrap_or_else(|e| e.into_inner());
    *current += 1;
    let lanes: Vec<Arc<Lane>> = lanes()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    for lane in lanes {
        lane.withdraw();
    }
}

/// Wait for a UDP socket on `instance` newer than `since_version`, blocking up
/// to `timeout`.
///
/// Returns `(version, fd)`, or `(since_version, -1)` if nothing newer arrived —
/// which is also what a lane whose socket never bound gets. A newer version
/// with fd `-1` means the socket was withdrawn. Never another
/// lane's descriptor. Pass `0` the first time; pass back the returned version
/// afterwards, so a socket announced before the caller existed is still seen
/// exactly once, and a node restart's replacement socket is seen even when the
/// kernel hands out the same fd number again.
pub fn next_fd(instance: &str, since_version: u64, timeout: Duration) -> (u64, RawFd) {
    match lane(instance).wait(since_version, timeout) {
        Some(announced) => (announced.version, announced.fd),
        None => (since_version, -1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    static TEST_GATE: Mutex<()> = Mutex::new(());

    struct Pause {
        stage: &'static str,
        instance: &'static str,
        arrived: std::sync::mpsc::Sender<()>,
        resume: Receiver<()>,
    }
    static PAUSE: Mutex<Option<Pause>> = Mutex::new(None);

    pub(super) fn pause_at(stage: &str, socket: &AppOwnedUdpSocket) {
        let pause = {
            let mut slot = PAUSE.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|p| p.stage == stage && socket.instance.as_deref() == Some(p.instance))
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            pause.arrived.send(()).unwrap();
            pause.resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }

    fn pause_worker(
        stage: &'static str,
        instance: &'static str,
    ) -> (Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (arrived, observed) = channel();
        let (resume, continued) = channel();
        let mut slot = PAUSE.lock().unwrap();
        assert!(slot.is_none());
        *slot = Some(Pause {
            stage,
            instance,
            arrived,
            resume: continued,
        });
        (observed, resume)
    }

    #[cfg(target_os = "linux")]
    fn wait_for_exit(worker: &std::path::Path, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while worker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not exit within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn withdrawal_fences_a_descriptor_already_received() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = channel();
        let worker = installed_worker(rx);
        tx.send(AppOwnedUdpSocket {
            instance: Some("withdraw-race".into()),
            fd: 71,
        })
        .unwrap();
        let (version, fd) = next_fd("withdraw-race", 0, Duration::from_secs(2));
        assert_eq!(fd, 71);
        let (arrived, resume) = pause_worker("received", "withdraw-race");
        tx.send(AppOwnedUdpSocket {
            instance: Some("withdraw-race".into()),
            fd: 72,
        })
        .unwrap();
        arrived.recv_timeout(Duration::from_secs(2)).unwrap();
        withdraw_all();
        let withdrawn = next_fd("withdraw-race", version, Duration::ZERO);
        resume.send(()).unwrap();
        drop(tx);
        wait_for_exit(&worker, Duration::from_secs(2));
        assert_eq!(withdrawn, (version + 1, -1));
        assert_eq!(
            next_fd("withdraw-race", 0, Duration::ZERO),
            withdrawn,
            "withdrawal must fence an already-received borrowed fd"
        );
    }

    #[cfg(target_os = "linux")]
    fn installed_worker(rx: Receiver<AppOwnedUdpSocket>) -> std::path::PathBuf {
        let tasks = || {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect::<Vec<_>>()
        };
        let before = tasks();
        install(rx);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(path) = tasks().into_iter().find(|p| {
                !before.contains(p)
                    && std::fs::read_to_string(p.join("comm"))
                        .unwrap_or_default()
                        .starts_with("myco-udp-fd")
            }) {
                return path;
            }
            assert!(std::time::Instant::now() < deadline, "worker did not start");
            std::thread::yield_now();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn withdrawal_serializes_with_a_validated_publication() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = channel();
        let worker = installed_worker(rx);
        let (arrived, resume) = pause_worker("validated", "publish-race");
        tx.send(AppOwnedUdpSocket {
            instance: Some("publish-race".into()),
            fd: 73,
        })
        .unwrap();
        arrived.recv_timeout(Duration::from_secs(2)).unwrap();
        let (started_tx, started) = channel();
        let (done_tx, done) = channel();
        let withdrawing = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            withdraw_all();
            done_tx.send(()).unwrap();
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let returned_while_publishing = done.recv_timeout(Duration::from_millis(200)).is_ok();
        resume.send(()).unwrap();
        drop(tx);
        withdrawing.join().unwrap();
        wait_for_exit(&worker, Duration::from_secs(2));
        assert_eq!(
            next_fd("publish-race", 0, Duration::ZERO).1,
            -1,
            "validated publication must finish before withdrawal can return"
        );
        assert!(
            !returned_while_publishing,
            "withdrawal returned during publication"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installed_live_worker_does_not_poll_at_quarter_second_intervals() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = channel();
        let worker = installed_worker(rx);
        tx.send(AppOwnedUdpSocket {
            instance: Some("idle-test".into()),
            fd: 91,
        })
        .unwrap();
        assert_eq!(next_fd("idle-test", 0, Duration::from_secs(2)).1, 91);
        let switches = || {
            std::fs::read_to_string(worker.join("status"))
                .unwrap()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("voluntary_ctxt_switches:")
                        .map(|v| v.trim().parse::<u64>().unwrap())
                })
                .unwrap()
        };
        std::thread::sleep(Duration::from_millis(100));
        let before = switches();
        std::thread::sleep(Duration::from_millis(1100));
        let wakeups = switches() - before;
        eprintln!("installed connected worker: {wakeups} voluntary context switches in 1100 ms");
        drop(tx);
        assert!(
            wakeups <= 1,
            "idle worker woke {wakeups} times; expected at most 1"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replacement_fences_received_old_fd_without_delaying_fresh_same_number_fd() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let (old_tx, old_rx) = channel();
        let worker = installed_worker(old_rx);
        old_tx
            .send(AppOwnedUdpSocket {
                instance: Some("replace-race".into()),
                fd: 81,
            })
            .unwrap();
        let (version, fd) = next_fd("replace-race", 0, Duration::from_secs(2));
        assert_eq!(fd, 81);
        let (arrived, resume) = pause_worker("received", "replace-race");
        old_tx
            .send(AppOwnedUdpSocket {
                instance: Some("replace-race".into()),
                fd: 82,
            })
            .unwrap();
        arrived.recv_timeout(Duration::from_secs(2)).unwrap();
        let (fresh_tx, fresh_rx) = channel();
        install(fresh_rx);
        fresh_tx
            .send(AppOwnedUdpSocket {
                instance: Some("replace-race".into()),
                fd: 81,
            })
            .unwrap();
        let fresh = next_fd("replace-race", version, Duration::from_millis(500));
        resume.send(()).unwrap();
        drop(old_tx);
        wait_for_exit(&worker, Duration::from_secs(2));
        assert_eq!(fresh, (version + 1, 81));
        assert_eq!(
            next_fd("replace-race", 0, Duration::ZERO),
            fresh,
            "old worker must not overwrite the replacement"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disconnect_exits_promptly_without_withdrawing_borrowed_fd() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = channel();
        let worker = installed_worker(rx);
        tx.send(AppOwnedUdpSocket {
            instance: Some("disconnect".into()),
            fd: 84,
        })
        .unwrap();
        let announced = next_fd("disconnect", 0, Duration::from_secs(2));
        assert_eq!(announced.1, 84);
        drop(tx);
        wait_for_exit(&worker, Duration::from_millis(500));
        // Channel ownership is not socket ownership. Only explicit withdrawal
        // invalidates the retained fd, as in the existing runtime contract.
        assert_eq!(next_fd("disconnect", 0, Duration::ZERO), announced);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn silent_superseded_worker_is_reaped_within_four_seconds_plus_margin() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let (old_tx, old_rx) = channel();
        let worker = installed_worker(old_rx);
        // Establish that the empty-channel worker is actually asleep before
        // replacement, rather than accidentally testing the pre-receive check.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !std::fs::read_to_string(worker.join("wchan"))
            .unwrap()
            .contains("futex")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "worker never blocked in recv"
            );
            std::thread::yield_now();
        }
        let (fresh_tx, fresh_rx) = channel();
        install(fresh_rx);
        wait_for_exit(&worker, Duration::from_secs(5));
        drop(old_tx);
        drop(fresh_tx);
    }

    #[test]
    fn fresh_install_after_withdrawal_reannounces_same_number() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let retained = lane("restart-after-withdraw");
        retained.announce(85);
        withdraw_all();
        let withdrawn = next_fd("restart-after-withdraw", 0, Duration::ZERO);
        assert_eq!(withdrawn, (2, -1));
        let (tx, rx) = channel();
        install(rx);
        tx.send(AppOwnedUdpSocket {
            instance: Some("restart-after-withdraw".into()),
            fd: 85,
        })
        .unwrap();
        assert_eq!(
            next_fd(
                "restart-after-withdraw",
                withdrawn.0,
                Duration::from_millis(500)
            ),
            (3, 85)
        );
    }

    /// The registry is process-global, so tests use instance names of their own
    /// rather than the real `"lan"` / `"aware"` ones.
    #[test]
    fn each_lane_only_ever_sees_its_own_descriptor() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = channel();
        install(rx);

        let send = |instance: &str, fd| {
            tx.send(AppOwnedUdpSocket {
                instance: Some(instance.to_string()),
                fd,
            })
            .unwrap()
        };
        send("test-aware", 41);
        send("test-lan", 42);

        // Deliberately read back in the opposite order to delivery: which fd a
        // lane gets is decided by the label, not by what arrived first.
        let (lan_v, lan_fd) = next_fd("test-lan", 0, Duration::from_secs(2));
        let (aware_v, aware_fd) = next_fd("test-aware", 0, Duration::from_secs(2));
        assert_eq!(lan_fd, 42);
        assert_eq!(aware_fd, 41);
        assert_eq!((lan_v, aware_v), (1, 1));

        // Nothing newer: the caller waits and is told nothing, rather than
        // being handed the other lane's socket or the same one twice.
        assert_eq!(
            next_fd("test-lan", lan_v, Duration::from_millis(50)),
            (lan_v, -1)
        );
        // A lane that never bound a socket is silent too.
        assert_eq!(
            next_fd("test-absent", 0, Duration::from_millis(50)),
            (0, -1)
        );

        // A node restart re-announces, and is seen even when the fd number
        // repeats — the version, not the number, is what says "re-bind this".
        send("test-lan", 42);
        assert_eq!(
            next_fd("test-lan", lan_v, Duration::from_secs(2)),
            (lan_v + 1, 42)
        );

        // A late consumer (a radio the user toggled on after the node started)
        // still learns the retained descriptor rather than blocking forever.
        assert_eq!(next_fd("test-aware", 0, Duration::from_millis(50)), (1, 41));

        // Held until here so the fan-out thread does not exit on a disconnect
        // before it has forwarded everything.
        drop(tx);
    }

    /// Calls `Lane::withdraw` directly: `withdraw_all` would also reach the
    /// lanes of the test above, which runs in parallel on the same registry.
    #[test]
    fn a_withdrawn_lane_reports_no_socket_under_a_new_version() {
        let _guard = TEST_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let lane = lane("test-withdraw");
        lane.withdraw(); // never announced: nothing to withdraw
        assert_eq!(
            next_fd("test-withdraw", 0, Duration::from_millis(50)),
            (0, -1)
        );

        lane.announce(7);
        let (v, fd) = next_fd("test-withdraw", 0, Duration::from_millis(50));
        assert_eq!((v, fd), (1, 7));

        // The holder of version 1 is told the socket is gone.
        lane.withdraw();
        assert_eq!(
            next_fd("test-withdraw", v, Duration::from_millis(50)),
            (v + 1, -1)
        );

        // Withdrawing again does not wake anyone.
        lane.withdraw();
        assert_eq!(
            next_fd("test-withdraw", v + 1, Duration::from_millis(50)),
            (v + 1, -1)
        );

        // The next node's socket is announced as usual.
        lane.announce(7);
        assert_eq!(
            next_fd("test-withdraw", v + 1, Duration::from_millis(50)),
            (v + 2, 7)
        );
    }
}
