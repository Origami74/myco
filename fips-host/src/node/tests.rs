use super::*;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

/// Records the hook calls, in order.
#[derive(Default)]
struct Log(Mutex<Vec<&'static str>>);

impl Log {
    fn calls(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().clone()
    }
}

impl Hooks for Log {
    fn attach(&self, _node: &mut fips::Node) {
        self.0.lock().unwrap().push("attach");
    }
    fn started(&self, _node: &fips::Node) {
        self.0.lock().unwrap().push("started");
    }
    fn draining(&self) {
        self.0.lock().unwrap().push("draining");
    }
    fn stopped(&self) {
        self.0.lock().unwrap().push("stopped");
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fips-host-node-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A node with one UDP transport on loopback: fips refuses to start with no
/// transport at all.
fn node(dir: &Path) -> fips::Node {
    let mut config = fips::Config::new();
    config.transports.udp = fips::config::TransportInstances::Single(fips::UdpConfig {
        bind_addr: Some("127.0.0.1:0".to_string()),
        ..Default::default()
    });
    prepare(&mut config, &dir.join("control.sock"));
    fips::Node::with_identity(fips::Identity::generate(), config).unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEFAULT_STOP_TIMEOUT + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn prepare_sets_what_every_embedder_needs() {
    let dir = temp_dir("prepare");
    let socket = dir.join("control.sock");
    std::fs::write(&socket, b"stale").unwrap();
    let mut config = fips::Config::new();
    prepare(&mut config, &socket);
    assert!(!config.tun.enabled, "the app owns the packet plane");
    assert!(
        config.dns.enabled,
        "answering .fips is what registers a key"
    );
    assert_eq!(config.dns.port, Some(0));
    assert!(config.node.control.enabled);
    assert_eq!(config.node.control.socket_path, socket.to_string_lossy());
    assert!(!socket.exists(), "a stale socket file must be removed");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The stop completes on its own, well inside the timeout: the last-resort
/// abort, which can leave transport tasks running, never fires.
#[test]
fn a_stop_drains_rather_than_aborts() {
    let dir = temp_dir("drain");
    let rt = runtime();
    let log = Arc::new(Log::default());
    let mut host = NodeHost::new(log.clone());
    host.set_node(node(&dir));

    assert_eq!(host.start(rt.handle()), Ok(Started::Running));
    assert!(host.is_running() && host.live().load(Ordering::Relaxed));
    wait_until("started", || log.calls().contains(&"started"));

    let at = Instant::now();
    host.stop();
    assert!(!host.is_running() && !host.live().load(Ordering::Relaxed));
    wait_until("drained", || !host.is_stopping());
    assert!(at.elapsed() < DEFAULT_STOP_TIMEOUT, "the abort fired");
    assert_eq!(log.calls(), ["attach", "started", "draining", "stopped"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_start_needs_a_node() {
    let rt = runtime();
    let mut host = NodeHost::new(Arc::new(Log::default()));
    assert_eq!(host.start(rt.handle()), Err(NoNode));
    assert!(!host.is_running());
}

#[test]
fn a_second_start_changes_nothing() {
    let dir = temp_dir("twice");
    let rt = runtime();
    let mut host = NodeHost::new(Arc::new(Log::default()));
    host.set_node(node(&dir));
    assert_eq!(host.start(rt.handle()), Ok(Started::Running));
    assert_eq!(host.start(rt.handle()), Ok(Started::AlreadyRunning));
    host.stop();
    wait_until("drained", || !host.is_stopping());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two nodes in one process would drive the same radios. A start during a
/// drain waits; the gate is held by hand, since on the host the real drain
/// is over in microseconds.
#[test]
fn a_start_during_a_drain_is_queued() {
    let dir = temp_dir("queue");
    let rt = runtime();
    let mut host = NodeHost::new(Arc::new(Log::default()));
    host.set_node(node(&dir));
    assert_eq!(host.start(rt.handle()), Ok(Started::Running));
    host.stop();
    wait_until("drained", || !host.is_stopping());

    host.stopping.store(true, Ordering::Release);
    host.set_node(node(&dir));
    assert_eq!(host.start(rt.handle()), Ok(Started::Queued));
    assert!(host.is_pending() && !host.is_running());
    assert!(host.poll_pending().is_none(), "still draining");

    host.stopping.store(false, Ordering::Release);
    assert_eq!(host.poll_pending(), Some(Ok(Started::Running)));
    assert!(host.is_running() && !host.is_pending());

    host.stop();
    wait_until("drained", || !host.is_stopping());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stop_cancels_a_queued_start() {
    let rt = runtime();
    let mut host = NodeHost::new(Arc::new(Log::default()));
    host.stopping.store(true, Ordering::Release);
    assert_eq!(host.start(rt.handle()), Ok(Started::Queued));
    host.stop();
    assert!(!host.is_pending());
}

/// A second stop while the first one's drain is still running leaves the
/// gate to the watchdog: a start stays queued, and nothing is retracted early.
/// The gate is held by hand, as the real drain is over in microseconds.
#[test]
fn a_second_stop_during_a_drain_keeps_the_gate() {
    let rt = runtime();
    let log = Arc::new(Log::default());
    let mut host = NodeHost::new(log.clone());
    host.stopping.store(true, Ordering::Release);
    host.stop();
    assert!(host.is_stopping(), "the watchdog still owns the gate");
    assert!(log.calls().is_empty(), "retracted under a draining node");
    assert_eq!(host.start(rt.handle()), Ok(Started::Queued));
}

/// Once a start is let through, the queued one is spent, even if the app's
/// node build then fails and it never calls `start`.
#[test]
fn a_start_let_through_clears_the_queue() {
    let rt = runtime();
    let mut host = NodeHost::new(Arc::new(Log::default()));
    host.stopping.store(true, Ordering::Release);
    assert_eq!(host.start(rt.handle()), Ok(Started::Queued));
    host.stopping.store(false, Ordering::Release);
    assert_eq!(host.ready(), Ok(()));
    assert!(!host.is_pending());
}

/// A stop with nothing running still retracts what a start would publish.
#[test]
fn a_stop_with_nothing_running_still_retracts() {
    let log = Arc::new(Log::default());
    let mut host = NodeHost::new(log.clone());
    host.stop();
    assert_eq!(log.calls(), ["stopped"]);
    assert!(!host.is_stopping());
}

/// A node whose task ended on its own counts as stopped, so the next start
/// rebuilds instead of finding it "running" forever.
#[test]
fn a_task_that_ended_on_its_own_is_rebuilt() {
    let dir = temp_dir("ended");
    let rt = runtime();
    let log = Arc::new(Log::default());
    let mut host = NodeHost::new(log.clone());
    host.set_node(node(&dir));
    assert_eq!(host.start(rt.handle()), Ok(Started::Running));
    wait_until("started", || log.calls().contains(&"started"));
    // The rx loop ends as if its packet channel had closed.
    let _ = host.shutdown.take().unwrap().send(());
    wait_until("ended", || host.task.as_ref().unwrap().is_finished());

    assert!(host.is_running(), "not noticed yet");
    host.set_node(node(&dir));
    assert_eq!(host.start(rt.handle()), Ok(Started::Running));
    host.stop();
    wait_until("drained", || !host.is_stopping());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A start that fails still tears down and retracts, and leaves the host
/// ready to try again.
#[test]
fn a_failed_start_tears_down() {
    let dir = temp_dir("fail");
    let rt = runtime();
    let log = Arc::new(Log::default());
    let mut host = NodeHost::new(log.clone());
    let mut config = fips::Config::new();
    prepare(&mut config, &dir.join("control.sock"));
    // No transport: fips refuses to start.
    host.set_node(fips::Node::with_identity(fips::Identity::generate(), config).unwrap());
    assert_eq!(host.start(rt.handle()), Ok(Started::Running));
    wait_until("torn down", || log.calls().contains(&"stopped"));
    assert_eq!(log.calls(), ["attach", "draining", "stopped"]);
    host.set_node(node(&dir));
    assert_eq!(host.start(rt.handle()), Ok(Started::Running), "rebuilt");
    host.stop();
    wait_until("drained", || !host.is_stopping());
    let _ = std::fs::remove_dir_all(&dir);
}
