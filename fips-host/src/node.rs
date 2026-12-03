//! **The node's lifecycle**: build its host-side config, start it on a tokio
//! runtime, stop it without blocking, and never let two run at once.
//!
//! What the app supplies:
//!
//! - the node itself, built from the app's identity and its own transports
//!   (after [`prepare`] has set the parts every embedder needs);
//! - [`Hooks`], called at the points where the app wires its platform
//!   bridges in and takes them out again.
//!
//! What this module does:
//!
//! - **Start.** The node moves into a task that runs `start()`, the rx loop
//!   and fips's own teardown.
//! - **Stop.** Sends the rx loop its shutdown signal and returns at once. A
//!   detached watchdog waits for the task. Only if it overruns
//!   [`DEFAULT_STOP_TIMEOUT`] is the task aborted.
//! - **No second node while the first drains.** Aborting a node's task does
//!   not stop its transports: their loops are separate tasks holding `Arc`s,
//!   and only `finish_shutdown` reaches them. A second node started on top
//!   would drive the same radios. So a start during a drain is queued, and
//!   [`NodeHost::poll_pending`] replays it once the old node is down.
//! - **A task that ended on its own** (start failed, packet channel closed)
//!   counts as stopped, so the next start rebuilds rather than sticking.
//! - **The `.fips` responder.** Published for [`crate::names`] once the node
//!   has started, retracted once it is down.
//!
//! The host's methods take `&mut self` and never await, so an app can call
//! them from a UI or FFI thread under its own lock.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// How long the watchdog waits for a stopping node before aborting its task.
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Set the parts of a node's config that every embedder needs:
///
/// - **No system TUN.** The app owns the packet plane, through
///   `enable_app_owned_tun` (in [`Hooks::attach`]) or not at all.
/// - **The `.fips` DNS responder on, port 0.** Answering `<npub>.fips` is
///   what puts a peer's key in the node's identity cache, and a dial to the
///   address alone has no key. Port 0 lets the kernel pick; read the address
///   back with `Node::dns_local_addr` once started; [`NodeHost`] publishes
///   it for [`crate::names`].
/// - **The control socket on, at `control_socket`.** It carries peer state
///   and platform-discovered peers. The default paths (`/run/fips`,
///   `$XDG_RUNTIME_DIR`, `/tmp`) are not writable by a sandboxed app, so the
///   app names one in its own storage. A stale file there is removed (see
///   [`clear_control_socket`]).
pub fn prepare(config: &mut fips::Config, control_socket: &Path) {
    config.tun.enabled = false;
    config.dns.enabled = true;
    config.dns.port = Some(0);
    config.node.control.enabled = true;
    config.node.control.socket_path = control_socket.to_string_lossy().into_owned();
    clear_control_socket(control_socket);
}

/// Unlink the control socket file before a node is built, so its bind gets
/// the path.
///
/// fips spawns its control accept loop without keeping the handle, so a
/// previous node's listener can outlive that node. Its bind refuses a path
/// that still answers, which would leave the new node with no control socket.
/// Unlinking leaves the orphan on an unnamed inode, unreachable and harmless.
///
/// Safe only where the path is private to this process and no node is
/// running on it, which [`NodeHost`] guarantees for the nodes it starts.
pub fn clear_control_socket(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => tracing::info!(path = %path.display(), "removed the previous control socket"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            path = %path.display(),
            error = %e,
            "could not remove the previous control socket; the node may fail to bind it"
        ),
    }
}

/// Where the app plugs into a node's lifecycle. Every method has an empty
/// default.
pub trait Hooks: Send + Sync + 'static {
    /// Before the node moves into its task, on the caller's thread: take its
    /// app-owned TUN, UDP, BLE or USB ends and hand them to the platform.
    fn attach(&self, _node: &mut fips::Node) {}

    /// `start()` succeeded; the rx loop is about to run. The only moment a
    /// `&Node` exists with its children bound, so read what was bound here,
    /// such as `dns_local_addr()`.
    fn started(&self, _node: &fips::Node) {}

    /// The node is about to tear its transports down. Withdraw anything the
    /// platform holds of them (socket descriptors) before they are closed and
    /// their numbers reused. Also called after a failed start, and before an
    /// abort.
    fn draining(&self) {}

    /// The node is down, or as down as an abort makes it. Retract what
    /// [`Hooks::started`] published. Also called after a failed start, and by
    /// a stop with no node running.
    fn stopped(&self) {}
}

/// What [`NodeHost::start`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// A node is now running.
    Running,
    /// One already was; nothing changed.
    AlreadyRunning,
    /// The previous node is still draining. The start is queued for
    /// [`NodeHost::poll_pending`].
    Queued,
}

/// [`NodeHost::start`] had no node to run: build one and
/// [`NodeHost::set_node`] it first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoNode;

impl std::fmt::Display for NoNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no node to start")
    }
}

impl std::error::Error for NoNode {}

/// Runs at most one fips node at a time. See the module docs.
pub struct NodeHost {
    hooks: Arc<dyn Hooks>,
    stop_timeout: Duration,
    /// Built and waiting for a start. Consumed by it: the rx loop owns the
    /// node, so a restart needs a fresh one.
    node: Option<fips::Node>,
    /// The runtime the running node was started on; the watchdog runs there.
    handle: Option<Handle>,
    task: Option<JoinHandle<()>>,
    shutdown: Option<oneshot::Sender<()>>,
    running: bool,
    /// Mirrors `running`, for tasks that have no `&self`: whether it makes
    /// sense to query the node's control socket or push it peers.
    live: Arc<AtomicBool>,
    /// Set by a stop, cleared by its watchdog once the task is gone.
    stopping: Arc<AtomicBool>,
    pending: bool,
}

impl NodeHost {
    pub fn new(hooks: Arc<dyn Hooks>) -> Self {
        Self {
            hooks,
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            node: None,
            handle: None,
            task: None,
            shutdown: None,
            running: false,
            live: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            pending: false,
        }
    }

    /// How long a stop may take before its task is aborted.
    pub fn with_stop_timeout(mut self, timeout: Duration) -> Self {
        self.stop_timeout = timeout;
        self
    }

    /// The node the next start runs. Replaces any node not yet started.
    pub fn set_node(&mut self, node: fips::Node) {
        self.node = Some(node);
    }

    /// Whether a built node waits for the next start.
    pub fn has_node(&self) -> bool {
        self.node.is_some()
    }

    /// The waiting node, if any: for reading its identity or config.
    pub fn node(&self) -> Option<&fips::Node> {
        self.node.as_ref()
    }

    /// Whether a node is running. A task that ended on its own still counts
    /// until the next [`NodeHost::start`] or [`NodeHost::ready`] notices.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Whether a stopped node is still draining.
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Whether a start waits for the drain to finish.
    pub fn is_pending(&self) -> bool {
        self.pending
    }

    /// A shared flag that is true while a node runs, for background tasks.
    pub fn live(&self) -> Arc<AtomicBool> {
        self.live.clone()
    }

    /// Whether a [`NodeHost::start`] now would start a node, rather than find
    /// one running or queue behind a drain. Notices a task that ended on its
    /// own. Lets the app skip building a node, or other work, that the start
    /// would not use. A start it rules out by a drain is queued.
    pub fn ready(&mut self) -> Result<(), Started> {
        if self.running && self.task.as_ref().is_some_and(|t| t.is_finished()) {
            tracing::warn!("fips loop task exited on its own; the next start rebuilds");
            self.task = None;
            self.shutdown = None;
            self.running = false;
            self.live.store(false, Ordering::Relaxed);
        }
        if self.running {
            return Err(Started::AlreadyRunning);
        }
        if self.stopping.load(Ordering::Acquire) {
            self.pending = true;
            return Err(Started::Queued);
        }
        // The start goes ahead now, so a queued one is spent even if the app's
        // build of the node then fails: that failure is reported once, not
        // retried on every poll.
        self.pending = false;
        Ok(())
    }

    /// Start the waiting node on `rt`. Never awaits.
    pub fn start(&mut self, rt: &Handle) -> Result<Started, NoNode> {
        if let Err(state) = self.ready() {
            return Ok(state);
        }
        let mut node = self.node.take().ok_or(NoNode)?;
        self.pending = false;
        self.hooks.attach(&mut node);
        // The rx loop serves until this fires, then drains in place. Dropping
        // the sender fires it too, so dropping the host stops the node.
        let (shutdown, signal) = oneshot::channel::<()>();
        let hooks = self.hooks.clone();
        let task = rt.spawn(async move {
            if let Err(e) = node.start().await {
                tracing::error!("fips node start failed: {e}");
                // A partial start can leave children up: tear down what exists.
                hooks.draining();
                node.finish_shutdown().await;
                stopped(&*hooks);
                return;
            }
            publish_responder(&node);
            hooks.started(&node);
            if let Err(e) = node
                .run_rx_loop_with_shutdown(async {
                    let _ = signal.await;
                })
                .await
            {
                tracing::warn!("fips rx loop ended: {e}");
            }
            // What actually stops the transports' own tasks.
            hooks.draining();
            node.finish_shutdown().await;
            stopped(&*hooks);
            tracing::info!("fips node stopped and its transports torn down");
        });
        self.handle = Some(rt.clone());
        self.task = Some(task);
        self.shutdown = Some(shutdown);
        self.running = true;
        self.live.store(true, Ordering::Relaxed);
        Ok(Started::Running)
    }

    /// Start a queued node once the previous one is down. Call it whenever
    /// convenient (a UI poll); it does nothing otherwise.
    pub fn poll_pending(&mut self) -> Option<Result<Started, NoNode>> {
        if !self.pending || self.is_stopping() {
            return None;
        }
        let rt = self.handle.clone()?;
        tracing::info!("previous node is down; starting the queued node");
        Some(self.start(&rt))
    }

    /// Stop the running node, without blocking and without leaving its
    /// transports up. Also cancels a queued start.
    pub fn stop(&mut self) {
        self.pending = false;
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        match (self.task.take(), self.handle.as_ref()) {
            (Some(task), Some(rt)) => {
                self.stopping.store(true, Ordering::Release);
                let stopping = self.stopping.clone();
                let hooks = self.hooks.clone();
                let timeout = self.stop_timeout;
                rt.spawn(async move {
                    let mut task = task;
                    if tokio::time::timeout(timeout, &mut task).await.is_err() {
                        tracing::error!(
                            timeout_secs = timeout.as_secs(),
                            "fips node teardown did not finish; aborting the loop task as a \
                             last resort — its transport tasks may survive and fight the next \
                             node for the radios"
                        );
                        task.abort();
                        let _ = task.await;
                        // The task never reached its own.
                        hooks.draining();
                        stopped(&*hooks);
                    }
                    // Opens the gate in `ready`, after the hooks above, so a
                    // queued start only ever publishes over a clean slate.
                    stopping.store(false, Ordering::Release);
                });
            }
            // A second stop during a drain: the first stop's watchdog owns the
            // gate and the retraction. Clearing them here would let a start
            // through beside the old node, whose late `stopped` would then
            // retract the new node's responder and descriptors.
            _ if self.stopping.load(Ordering::Acquire) => {}
            _ => {
                stopped(&*self.hooks);
                self.stopping.store(false, Ordering::Release);
            }
        }
        self.live.store(false, Ordering::Relaxed);
        self.running = false;
    }
}

/// Publish where the node's `.fips` responder bound, for
/// [`crate::names::resolve`]. `None` means it never came up (its bind only
/// warns), and `.fips` names then go unregistered rather than resolve to an
/// address the node has no key for.
fn publish_responder(node: &fips::Node) {
    let addr = node.dns_local_addr();
    match addr {
        Some(addr) => tracing::info!(%addr, "fips DNS responder listening"),
        None => tracing::warn!("fips DNS responder is not running; .fips will not resolve"),
    }
    crate::names::set_responder(addr);
}

/// The node is down: retract its responder, which kept answering for the
/// whole drain, then tell the app.
fn stopped(hooks: &dyn Hooks) {
    crate::names::set_responder(None);
    hooks.stopped();
}

#[cfg(test)]
mod tests;
