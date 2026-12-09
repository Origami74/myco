use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::action::NativeAppAction;
use crate::content::{CacheView, Content};
use crate::control_client::PeerView;
use crate::identity_store;
use crate::state::{
    AppState, BleAdvert, BlePeer, BleStatus, IdentityView, NodeStatus, WifiAwareStatus,
};

/// The node runs **several** UDP transport instances, not one, and everything
/// below names them: one for the LAN/AP lane, and a fixed pool for Wi-Fi Aware.
///
/// One socket cannot serve both lanes. Android routes by the network a socket
/// is *marked* with, not by destination alone: `Network.bindSocket` pins a
/// descriptor to one `android.net.Network`, and a socket pinned to
/// infrastructure Wi-Fi cannot reach a Wi-Fi Aware peer, whose NDP is a
/// separate `Network` with its own routing table. With a single shared socket
/// the AP lane's bind won, so Aware discovery worked end to end (match, npub
/// exchange, NDP up) and then every dial over it timed out in the handshake.
///
/// So: one instance per lane, each pinned by its own Kotlin radio (see
/// [`crate::udp_fd_bridge`]), and peer addresses qualified with the instance
/// name (`"udp/lan"`, `"udp/aware0"`) so fips dials down the lane the peer was
/// actually observed on rather than whichever transport id sorted lowest.
const LAN_UDP_INSTANCE: &str = "lan";

/// The Wi-Fi Aware lane's instance **pool** — one socket per concurrent peer.
///
/// The same exclusivity that separates the lanes also separates peers *within*
/// the Aware lane: every NDP is its own `android.net.Network`, so a single
/// socket can be marked for only one of them and the most recent bind silently
/// blackholes the rest. That, and not the chipset, is what limited Aware to one
/// peer — a Pixel 7 Pro advertises 8 concurrent data paths and a Galaxy A52s 2,
/// against the one Myco carried. See `reference/aware-multipeer-limit.md`.
///
/// These are the names a pool can draw on; how many are actually bound is the
/// chipset's answer, not a constant — see [`aware_udp_slots`]. A **fixed set**
/// rather than an instance per peer because fips builds its transports from
/// config at node start (`create_transports`) and has no way to add one at
/// runtime; the cap bounds what an implausible capability report can cost us in
/// bound sockets.
///
/// The slot is chosen by `AwareRadio`, which pins slot *i*'s socket to peer
/// *i*'s NDP and pushes the peer under the lane label `"aware<i>"`.
const AWARE_UDP_INSTANCES: [&str; 8] = [
    "aware0", "aware1", "aware2", "aware3", "aware4", "aware5", "aware6", "aware7",
];

/// How many instances to bind when the chipset has not said otherwise — an API
/// below 33 (`Characteristics.getNumberOfSupportedDataPaths()` is 33+, above
/// our minSdk of 29), or a first launch with Wi-Fi off, when the capability is
/// simply not readable yet.
///
/// Four is a room-sized guess, and it is only ever the guess: the real number
/// is persisted the first time Kotlin can read it and used from then on.
const AWARE_UDP_DEFAULT_SLOTS: u8 = 4;

/// UDP port for the LAN / `!FIPS` AP lane. Unchanged at 4871: this lane talks
/// to desktop fips nodes today and works, and desktop peers are discovered by
/// mDNS advert, so moving it would break a working lane for nothing.
const LAN_UDP_PORT: u16 = 4871;

/// First UDP port of the Wi-Fi Aware pool: slot *i* binds `base + i`, so
/// `aware0…aware3` listen on 4872–4875. Both peers bind their own and exchange
/// over the NDP — symmetric, no listener/dialer roles. UDP is fips's native
/// transport and the LAN-discovery path (which this reuses) is already UDP +
/// scoped link-local IPv6. See docs/design/fips/wifi-aware-interop.md.
///
/// **The port is per peer, and that is what makes the pool work.** A phone
/// advertises, in the Aware identity exchange, the port of the socket it has
/// pinned to *that* peer's NDP, and is dialled there. A peer discovered before
/// its slot is known is told the base port, which is slot 0 — so a pair of
/// phones needs no correction at all, and a phone on a build from before this
/// port existed (which advertises no port and listens on [`LAN_UDP_PORT`]) is
/// still reachable. `AwareRadio` formats `"[fe80::x%ifindex]:<peer's port>"`;
/// see its `parsePeer`.
const AWARE_UDP_BASE_PORT: u16 = 4872;

/// Which UDP transport instance a Kotlin radio's lane rides.
///
/// `lane` is the label the radio itself pushes (`AwareRadio` sends the slot it
/// allocated the peer — `"aware0"`… — and `ApRadio` sends `"udp"`); this is the
/// single place it is turned into a fips instance name, so the name a socket is
/// pinned by and the name a dial is routed by cannot drift apart.
///
/// A bare `"aware"` is a radio from before the pool existed and takes slot 0,
/// which is the port such a build advertises anyway. Anything else — including
/// a slot number beyond the pool, which would mean Kotlin and this file
/// disagree about its size — is the AP lane, the one that behaves as UDP always
/// has. Kotlin reads the size from [`WifiAwareStatus::slots`] rather than
/// keeping its own copy, so that case is a bug, not a version skew.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn udp_instance_for_lane(lane: &str) -> &'static str {
    if lane == "aware" {
        return AWARE_UDP_INSTANCES[0];
    }
    // The public-node lane: Kotlin pins it to the default internet network.
    if lane == crate::public_nodes::PUBLIC_UDP_INSTANCE {
        return crate::public_nodes::PUBLIC_UDP_INSTANCE;
    }
    AWARE_UDP_INSTANCES
        .iter()
        .find(|instance| **instance == lane)
        .copied()
        .unwrap_or(LAN_UDP_INSTANCE)
}

/// The lane *family* a slot-qualified label belongs to: `"aware2"` → `"aware"`,
/// anything else unchanged.
///
/// Which socket carries a peer is a routing fact; which radio saw it is what
/// the Dev tab reports and what `merge_peers` overrides on. Only the first is
/// per slot, so [`crate::lane_observation`] records the family and never grows
/// a row per slot for what is one lane.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn lane_family(lane: &str) -> &str {
    let trimmed = lane.trim_end_matches(|c: char| c.is_ascii_digit());
    if trimmed.is_empty() {
        lane
    } else {
        trimmed
    }
}

/// How many peers the Aware lane can carry at once: **what the chipset says it
/// supports**, clamped to what this file can name.
///
/// Sizing the pool to the hardware rather than to a constant is what stops the
/// two mistakes a constant makes at once — a Galaxy A52s holding idle sockets
/// it can never use (it supports 2 concurrent data paths), and a Pixel 7 Pro
/// refusing a fifth peer it could have carried (it supports 8).
///
/// `reported` is Kotlin's last answer from
/// `Characteristics.getNumberOfSupportedDataPaths()`, persisted in
/// [`crate::settings_store`]. `None` — never readable, or a host build — falls
/// back to [`AWARE_UDP_DEFAULT_SLOTS`]. A reported 0 is not taken at face
/// value: it would leave the lane with no socket at all, which is worse than a
/// guess, so it clamps up to one.
pub(crate) fn aware_udp_slots(reported: Option<u8>) -> u8 {
    reported
        .unwrap_or(AWARE_UDP_DEFAULT_SLOTS)
        .clamp(1, AWARE_UDP_INSTANCES.len() as u8)
}

/// How often the peer view is refreshed from the node. With the UI's own
/// one-second poll of the core, a peer appears or vanishes within ~2 s.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const PEER_REFRESH: Duration = Duration::from_secs(1);

/// How often Library sites that are not ready are looked for again, through
/// the neighborhoods and the internet.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const LIBRARY_RETRY_EVERY: Duration = Duration::from_secs(30);

/// Consecutive failed `show_peers` queries before the peer feed is reported as
/// broken in [`AppState::error`].
///
/// A failure on the first tick after `StartNode` is normal: fips binds the
/// control socket *inside* `run_rx_loop`, which only begins after
/// `node.start()` completes, so there is a startup window where the node is up
/// and the socket is not yet accepting. Three ticks is ~24s — long past that
/// window, and short enough to be visible while the fault is still on screen.
///
/// Shouting matters because the failure is otherwise invisible at every layer
/// at once: the Dev tab's peer rows come from this same source so they read as
/// "no peers nearby", the relay-reachability rows come from the relay pool and
/// keep populating, and the radios' own diagnostics are Myco-owned and keep
/// reporting "discovering". A bind failure in fips only warns and lets its task
/// exit; the node keeps running.
const PEER_FEED_FAILURES_BEFORE_ERROR: u32 = 3;

/// How long a `StopNode` waits for the node's own graceful teardown before
/// giving up and aborting the loop task.
///
/// fips bounds the drain itself with `node.drain_timeout_secs` (2s by default)
/// and the teardown after it is a handful of `abort()`s plus a best-effort
/// `stop_advertising`, so this only has to be comfortably longer than that.
/// Reaching it means the transports leaked — exactly the failure the graceful
/// path exists to prevent — so it is logged at error level, and the abort is the
/// last resort that keeps the toggle from wedging forever.
const NODE_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Empty the shell cache on the runtime rather than the caller's thread:
/// deleting up to the whole blob budget must not hold the UI. Usage figures
/// follow on the next state poll.
fn spawn_clear_cache(rt: &tokio::runtime::Runtime, content: Arc<Content>) {
    rt.spawn(async move {
        if let Err(e) = content.clear_cache().await {
            tracing::warn!(error = %e, "clearing the cache failed");
        }
    });
}

/// How often the shell cache is tidied: expired events swept (here and in
/// the local relay), evicted to budget, index snapshotted if it changed.
const CACHE_UPKEEP_EVERY: Duration = Duration::from_secs(15 * 60);

/// How the control-socket peer feed is doing. Written by the 8s tick (a
/// detached task with no `&mut self`), read synchronously by `state()`.
#[derive(Clone, Debug, Default)]
struct PeerFeedHealth {
    /// Failed queries since the last success. Reset to zero on any success.
    consecutive_failures: u32,
    /// The most recent failure's reason, for the error banner.
    last_error: String,
}

/// The app runtime behind the FFI. Owns the device identity, a multi-thread
/// Tokio runtime, and the embedded fips node. A `Mutex<AppRuntime>` is what the
/// opaque JNI handle wraps (see `jni_abi`); on the host it is driven directly.
///
/// The node's background work (BLE accept/scan/probe loops, Noise handshakes)
/// runs on `rt`'s worker threads after `node.start()`, so it keeps progressing
/// between FFI polls. P1 does not drive the node's packet loop (`run_rx_loop`)
/// — that is the TUN/sync path, which arrives in P2.
pub struct AppRuntime {
    app_version: String,
    /// App-private data dir, kept so the node can be rebuilt on a BLE off→on
    /// cycle (run_rx_loop consumes the node, so restart needs a fresh one).
    data_dir: String,
    rev: u64,
    error: String,
    /// The custom relay URL as last saved — which is what the settings screen
    /// should show, even though the running store is still the previous one
    /// until the app is restarted.
    pending_relay_url: String,
    /// The custom Blossom URL as last saved, for the same reason.
    pending_blossom_url: String,
    /// The chipset's concurrent-data-path count as last reported by Kotlin.
    /// Held here as well as on disk so a state snapshot — which happens on
    /// every dispatch — does not re-read the settings file.
    aware_data_paths: Option<u8>,
    /// How many Aware UDP instances the **running** node actually bound.
    ///
    /// Not the same as what [`Self::aware_data_paths`] would produce, and the
    /// difference matters: this is the number Kotlin is told, and the radio
    /// allocates slots from it. Reporting a pending, larger value would have
    /// the radio pin `aware5` — an instance the node never bound, whose fd
    /// never arrives and whose dial fips would refuse. A capability that lands
    /// after the node is up therefore changes nothing until the next start.
    aware_slots: u8,
    identity: IdentityView,
    ble_enabled: bool,
    wifi_aware_enabled: bool,
    node_running: bool,
    node_status: String,
    /// Tokio runtime hosting the node's tasks. `None` only if it failed to build.
    rt: Option<Runtime>,
    /// The embedded fips node, held until `StartNode` moves it into the loop task.
    node: Option<fips::Node>,
    /// Whether the node's loop task is live, shared with the detached 8s tick so
    /// it does not query a control socket that cannot exist yet. Mirrors
    /// `node_running`, which the tick has no `&self` to read.
    node_live: Arc<AtomicBool>,
    /// The background task running `node.start()`, the rx loop, and the node's
    /// own graceful teardown. It is *completing* — not aborting — that stops the
    /// transports; see [`AppRuntime::stop_node`].
    loop_task: Option<JoinHandle<()>>,
    /// Fires the rx loop's shutdown signal. Sending on it (or dropping it) makes
    /// `Node::run_rx_loop_with_shutdown` enter fips's bounded drain and return,
    /// after which the loop task calls `Node::finish_shutdown` and the
    /// transports are genuinely down.
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    /// Set at `StopNode` and cleared only once the loop task has actually
    /// finished. [`AppRuntime::start_node`] refuses to build a second node while
    /// it is set: two live nodes fighting over the single Kotlin BLE radio is
    /// the failure this whole dance exists to prevent. Shared and atomic because
    /// the detached watchdog that clears it has no `&mut self`.
    stopping: Arc<AtomicBool>,
    /// A `StartNode` that arrived while `stopping` was still set, replayed by
    /// [`AppRuntime::poll_pending_start`] on the next state read.
    start_pending: bool,
    /// The content layer (embedded relay + Blossom + gateway + Library). `None`
    /// only on a startup error (no valid data dir).
    content: Option<Arc<Content>>,
    /// Live napplet sessions, one per open window. Built on first use.
    napplet_host: Option<Arc<crate::napplet::NappletHost>>,
    /// The logged-in user: the key napplets sign with, and the Settings
    /// header. `None` only on a startup error.
    account: Option<crate::account::Account>,
    /// The relay hub, once the content layer has stood it up. Napplet publishes
    /// go through it so they reach live subscriptions exactly as a socket-borne
    /// event does.
    relay_hub: Arc<std::sync::Mutex<Option<Arc<crate::mesh_relay::RelayHub>>>>,
    /// Neighborhood links and the service that sets them up (`/nh` on the
    /// auth plane). `None` when the runtime failed to start.
    link_service: Option<crate::neighbor::service::LinkService>,
    /// The device's neighborhoods, built with the napplet host (see
    /// [`AppRuntime::neighbors`]).
    neighbors: Option<Arc<crate::neighbor::Neighbors>>,
    dormant_neighborhoods: std::sync::Mutex<crate::neighbor::store::ReadCache>,
    /// The link screen's open invitation and last status line.
    link_ui: Arc<std::sync::Mutex<crate::neighbor::view::NeighborhoodsView>>,
    /// The shown invitation left the phone (copied or shared): replacing or
    /// clearing it leaves it to expire rather than revoking it.
    invite_left: bool,
    /// A fetched napplet awaiting the user's answer on install review. Written
    /// by the fetch task, cleared when the user installs or dismisses.
    napplet_review: Arc<std::sync::Mutex<Option<crate::napplet::NappletReview>>>,
    /// Update reviews waiting on the window that opened them, keyed by
    /// `<npub>:<d>`: an open found the served version declaring more than
    /// was reviewed. Written by [`NappletOpenRequest::run`], answered by
    /// `AcceptNappletUpdate`. Apart from `napplet_review` on purpose — the
    /// sheet is drawn over the napplet's window, not queued on the Apps
    /// screen, and it must not hold the slot NAP-LINK admission reads.
    napplet_updates: NappletUpdates,
    /// NAP-INTENT default handlers, from settings — shared with the catalog
    /// so a default the user sets routes the very next invoke.
    intent_defaults: crate::intent::IntentDefaults,
    /// Last peer snapshot the peer tick pulled off the control socket.
    ///
    /// `state()` runs on the FFI thread holding the reducer mutex and must
    /// never block, so it reads this cache rather than querying.
    peer_cache: Arc<std::sync::Mutex<Vec<PeerView>>>,
    /// Whether the peer feed is working, so an unbound control socket surfaces
    /// as an error instead of an empty room. See
    /// [`PEER_FEED_FAILURES_BEFORE_ERROR`].
    peer_feed: Arc<std::sync::Mutex<PeerFeedHealth>>,
    /// Crash-surviving history for the BLE attempt log (D-13). Shared so the
    /// rate-limited flush can be spawned onto the tokio runtime rather than
    /// running on the FFI thread. `None` only on a startup error, in which case
    /// attempts simply have no persistence — never an `AppState.error`.
    attempt_store: Option<Arc<crate::attempt_store::AttemptStore>>,
    /// Public internet mesh nodes (N10): the user's choices, the nodes read
    /// off Nostr, and the dial state the driver task keeps. `None` only on a
    /// startup error, where there is no data dir to persist choices to.
    public_nodes: Option<Arc<crate::public_nodes::PublicNodes>>,
    /// Wakes the link presence loop when Myco comes on screen, so peers that
    /// backed off while unreachable are checked again at once.
    presence_wake: Arc<tokio::sync::Notify>,
}

impl AppRuntime {
    /// Build the runtime for a data dir. Never panics: a startup failure is
    /// captured into [`AppState::error`] so the UI can surface it, mirroring
    /// nostr-vpn's `error_state`.
    pub fn new(data_dir: &str, app_version: &str) -> Self {
        match Self::try_new(data_dir, app_version) {
            Ok(rt) => rt,
            Err(e) => Self::from_error(app_version, &e.to_string()),
        }
    }

    /// The pool size the *next* node build will use, from the last capability
    /// Kotlin reported. Read at each build rather than cached, so a report that
    /// arrived while the previous node was running is picked up.
    fn configured_aware_slots(data_dir: &str) -> u8 {
        aware_udp_slots(crate::settings_store::load(Path::new(data_dir)).aware_data_paths)
    }

    fn try_new(data_dir: &str, app_version: &str) -> anyhow::Result<Self> {
        std::fs::create_dir_all(Path::new(data_dir))?;

        // Multi-thread runtime so the node's spawned tasks self-drive between
        // FFI polls (see the struct doc).
        let rt = Runtime::new().map_err(|e| anyhow::anyhow!("tokio runtime: {e}"))?;

        let aware_slots = Self::configured_aware_slots(data_dir);
        let node = Self::build_node(data_dir, false, aware_slots)?;
        let mut identity = IdentityView::from_identity(node.identity());
        // FIPS's effective IPv6 MTU (transport_mtu - 77). The VpnService sets this
        // on the TUN and the MSS clamp derives from it, so packets fit the mesh.
        identity.fips_mtu = node.effective_ipv6_mtu();
        // NAP-NEIGHBOR's links, reached at this device's FIPS address. A Tor or
        // public base joins `bases` when the user turns one on.
        let link_service = {
            let npub = &identity.own_npub;
            crate::neighbor::service::LinkService {
                links: Arc::new(crate::neighbor::link::Links::open(Path::new(data_dir))),
                neighbors: Arc::default(),
                bases: vec![format!(
                    "http://{npub}.fips:{}",
                    crate::auth_service::AUTH_PORT
                )],
                nearby: Arc::default(),
                blob_sends: Arc::default(),
            }
        };
        // Myco's own sockets reach the mesh through a userspace stack on the
        // node's address, so they need no VpnService (see `mesh_net`). Started
        // before the servers below, which listen on it.
        #[cfg(target_os = "android")]
        crate::mesh_net::init(
            rt.handle(),
            fips::fips_core::identity::Ipv6Address::from_node_addr(node.node_addr()).to_ipv6(),
        );

        // The content layer (relay + Blossom + gateway + Library) lives for the
        // whole process; it is independent of the node's start/stop lifecycle.
        // The backend is chosen before anything else opens, so the setting has to
        // come off disk first. A custom relay means the embedded store stays on
        // disk but stops serving (`reference/thinning-custom-relay.md`, D3).
        let settings = crate::settings_store::load(Path::new(data_dir));
        let custom_relay = settings.relay_url().map(|url| {
            tracing::info!(url, "content: using a custom relay");
            Arc::new(crate::remote_backend::RemoteBackend::new(url))
        });
        let custom_blobs = settings.blossom_url().map(|url| {
            tracing::info!(url, "content: using a custom blob store");
            Arc::new(crate::remote_blobs::RemoteBlobStore::new(
                url,
                Arc::new(std::sync::Mutex::new(None)),
            ))
        });
        let content = Arc::new(Content::open_with_caches(
            Path::new(data_dir),
            custom_relay,
            custom_blobs,
            settings.cache_limits(),
        )?);

        // The shell cache: its indexes are loaded (and repaired, after a kill)
        // once, off the startup path; after that a light upkeep every quarter
        // hour — expiry, eviction, and a snapshot only when something changed.
        {
            let content = content.clone();
            rt.spawn(async move {
                content.start_caches().await;
                let mut tick = tokio::time::interval(CACHE_UPKEEP_EVERY);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // The first tick fires at once; startup just did that work.
                tick.tick().await;
                loop {
                    tick.tick().await;
                    content.upkeep_caches().await;
                }
            });
        }

        // The device keypair (same nsec the node uses) signs uploads to a
        // custom Blossom server.
        if let Ok(nsec) = identity_store::load_or_generate(Path::new(data_dir)) {
            content.set_device_keys(&nsec);
        }

        // Install the IP online-fallback pull source so a pasted nsite link can
        // be fetched over normal internet (the P2 content-entry path). Gated by
        // `sync.offline_only` (a P3 setting); on by default in P2. Manifests
        // are looked for on the author's NIP-65 relays too, not only the
        // defaults (`IpPeerSource::with_author_outbox`).
        content.set_source(Arc::new(
            crate::ip_source::IpPeerSource::with_defaults().with_author_outbox(Arc::new(
                crate::ip_source::AuthorOutbox::new(content.relay()),
            )),
        ));

        // Re-list Library ("installed") sites as ready/incomplete by checking the
        // persisted stores — the relay + Blossom survive a restart, the in-memory
        // status map does not.
        rt.spawn(content.clone().refresh_library_status());

        // The default napplets (`DEFAULT_NAPPLETS`), pinned with defaults
        // only: what each declares is reviewed the first time it opens.
        seed_default_napplets(&content, &rt, Path::new(data_dir));

        // The account: a guest on first launch, so every install has an
        // identity from the start. Its profile is stored here at once and
        // published to the internet whenever the internet is there.
        let account = crate::account::Account::start(
            Path::new(data_dir).to_path_buf(),
            crate::account::AccountContext {
                relay: content.relay(),
                blobs: content.blobs(),
                offline_only: {
                    let content = content.clone();
                    Arc::new(move || content.is_offline_only())
                },
                https: Arc::new(crate::resource_https::NappletHttps::new(content.clone())),
                // The defaults, plus the indexers, which are where other
                // clients look up a profile and its relay lists.
                relays: {
                    let mut relays = crate::ip_source::default_relays();
                    relays.extend(crate::ip_source::indexer_relays());
                    relays
                },
                avatar_servers: crate::account::default_avatar_servers(),
            },
            rt.handle().clone(),
        );

        // Peer state now comes off the node's control socket, so the tick needs
        // somewhere to publish it and somewhere to record whether the feed
        // works at all. Both are read synchronously by `state()`.
        let peer_cache: Arc<std::sync::Mutex<Vec<PeerView>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let peer_feed: Arc<std::sync::Mutex<PeerFeedHealth>> =
            Arc::new(std::sync::Mutex::new(PeerFeedHealth::default()));
        // Nearby reads who is in reach off the same snapshot, with the
        // radios' lane record to tell Wi-Fi Aware from plain UDP.
        link_service
            .nearby
            .set_direct(Arc::new(crate::neighbor::nearby::SnapshotPeers {
                peers: peer_cache.clone(),
                lanes: Box::new(|| {
                    #[cfg(target_os = "android")]
                    {
                        crate::lane_observation::snapshot()
                    }
                    #[cfg(not(target_os = "android"))]
                    {
                        std::collections::HashMap::new()
                    }
                }),
            }));
        let node_live = Arc::new(AtomicBool::new(false));
        let presence_wake = Arc::new(tokio::sync::Notify::new());
        let public_nodes = Arc::new(crate::public_nodes::PublicNodes::new(
            data_dir,
            crate::public_nodes::PublicNodeSettings::load(Path::new(data_dir)),
        ));

        #[allow(unused_mut)]
        let mut mesh_warning = String::new();
        // Filled by the content layer below (Android only, where the servers
        // run); a napplet publish falls back to storing when it is empty.
        let relay_hub: Arc<std::sync::Mutex<Option<Arc<crate::mesh_relay::RelayHub>>>> =
            Arc::new(std::sync::Mutex::new(None));

        #[cfg(target_os = "android")]
        {
            use std::net::SocketAddr;
            let _guard = rt.enter(); // runtime context for TcpListener::from_std

            // The relay hub the in-app WebView and napplets share (shared store
            // + live bus). Other phones never reach it: what they carry
            // arrives through neighborhood links instead.
            let hub = crate::mesh_relay::RelayHub::with_cache(
                content.pinned_relay(),
                content.cache_relay(),
            );
            // Kept, not only handed to the server: a napplet publishing
            // through a capability has no socket to arrive on, and it must
            // still reach this device's subscriptions.
            *relay_hub.lock().unwrap() = Some(hub.clone());

            // Loopback only: the in-app nsite WebView talks to
            // `ws://localhost:4870` / `ws://127.0.0.1:4870`.
            match crate::mesh_relay::bind("127.0.0.1:4870".parse::<SocketAddr>().unwrap()) {
                Ok(listener) => {
                    let hub = hub.clone();
                    rt.spawn(async move {
                        if let Err(e) = crate::mesh_relay::serve_on_hub(hub, listener).await {
                            tracing::error!(error = %e, "loopback relay server exited");
                        }
                    });
                }
                Err(e) => {
                    // Critical: the in-app nsites connect to ws://localhost:4870, so
                    // if another app holds it they'll silently talk to the WRONG
                    // relay (you'd see messages that aren't yours). Flag it loudly;
                    // the UI watches for "port 4870" to pop a warning.
                    add_warning(
                        &mut mesh_warning,
                        format!(
                            "Another app is using port 4870 — Myco's relay couldn't start, \
                             so apps will talk to the wrong relay. Close the other app and \
                             restart Myco. ({e})"
                        ),
                    );
                }
            }
            // The auth plane: the one port open to other phones, carrying the
            // link handshake and then each link's relay and blobs.
            // Neighborhood links: check on each peer so "here now" is true.
            rt.spawn(crate::neighbor::service::keep_in_touch(
                link_service.links.clone(),
                presence_wake.clone(),
            ));
            // Nearby: ephemeral links with whoever is directly in reach.
            rt.spawn(crate::neighbor::nearby::keep_nearby(
                link_service.clone(),
                identity.own_npub.clone(),
            ));
            let port = crate::auth_service::AUTH_PORT;
            let (listeners, unreachable) = crate::mesh_net::peer_listeners(port);
            // With the mesh stack up, only its connections carry a source
            // address FIPS vouches for; see `auth_service::serve`.
            let has_stack = listeners
                .iter()
                .any(|l| matches!(l, crate::mesh_net::PeerListener::Stack(_)));
            for listener in listeners {
                let links = link_service.clone();
                let trusted =
                    !has_stack || matches!(listener, crate::mesh_net::PeerListener::Stack(_));
                rt.spawn(async move {
                    if let Err(e) = crate::auth_service::serve(links, listener, trusted).await {
                        tracing::error!(error = %e, "auth service exited");
                    }
                });
            }
            if let Some(e) = unreachable {
                add_warning(
                    &mut mesh_warning,
                    format!(
                        "Another app is using port {port} — Myco can't accept \
                         invitations, so new people won't be able to join your \
                         neighborhoods. ({e})"
                    ),
                );
            }
            // The node's control socket: peer state, and platform-discovered
            // peers pushed in.
            let control = crate::control_client::ControlClient::new(
                crate::control_client::socket_path(data_dir),
            );

            // Platform-discovered peers (Wi-Fi Aware, the AP lane) reach the
            // node over the same socket. The Kotlin radios push into a bounded
            // queue from their own callback threads; this task owns the client
            // and issues `connect`. Spawned once for the process, so it spans
            // node rebuilds and the window before the first StartNode.
            crate::platform_peers::spawn_drainer(&rt, control.clone(), node_live.clone());

            // Public internet mesh nodes: reads their adverts off Nostr and
            // dials the chosen ones over the internet lane, when the user has
            // opted in and the internet is there. Its own cadence, because
            // most of what it does is wait.
            rt.spawn(public_nodes.clone().run(
                control.clone(),
                content.clone(),
                peer_cache.clone(),
                node_live.clone(),
            ));

            // Peer state, every second. fips's control socket has no push, so
            // this is a poll — but `show_peers` is answered from a published
            // snapshot, off the node's rx loop, so it is cheap.
            {
                let peer_cache = peer_cache.clone();
                let peer_feed = peer_feed.clone();
                let node_live = node_live.clone();
                let control = control.clone();
                rt.spawn(async move {
                    let mut tick = tokio::time::interval(PEER_REFRESH);
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tick.tick().await;
                        // Nothing binds the socket until the node's rx loop is
                        // up; querying before then would only manufacture
                        // failures for the health counter to shout about.
                        if !node_live.load(Ordering::Relaxed) {
                            continue;
                        }
                        match control.show_peers().await {
                            Ok(peers) => {
                                *peer_cache.lock().unwrap() = peers;
                                let mut health = peer_feed.lock().unwrap();
                                health.consecutive_failures = 0;
                                health.last_error.clear();
                            }
                            Err(e) => {
                                // The last snapshot is deliberately kept:
                                // stale peer rows plus a visible error beat
                                // an empty list that reads as a quiet room.
                                let mut health = peer_feed.lock().unwrap();
                                health.consecutive_failures =
                                    health.consecutive_failures.saturating_add(1);
                                health.last_error = e.clone();
                                let n = health.consecutive_failures;
                                drop(health);
                                tracing::warn!(
                                    error = %e,
                                    consecutive_failures = n,
                                    "peer state query failed"
                                );
                            }
                        }
                    }
                });
            }

            // Library sites and preinstalled napplets not here yet, retried
            // on their own slower cadence: a neighbor coming into reach, or
            // the internet coming back, finishes them.
            {
                let content = content.clone();
                let node_live = node_live.clone();
                let fetching = Arc::default();
                rt.spawn(async move {
                    let mut tick = tokio::time::interval(LIBRARY_RETRY_EVERY);
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tick.tick().await;
                        if !node_live.load(Ordering::Relaxed) {
                            continue;
                        }
                        for addr in content.retriable_library_addrs() {
                            let content = content.clone();
                            tokio::spawn(async move { content.open_site(addr).await });
                        }
                        retry_missing_defaults(&content, &fetching);
                    }
                });
            }
        }

        Ok(Self {
            app_version: app_version.to_string(),
            data_dir: data_dir.to_string(),
            napplet_host: None,
            account: Some(account),
            napplet_review: Arc::new(std::sync::Mutex::new(None)),
            napplet_updates: Default::default(),
            intent_defaults: Arc::new(std::sync::RwLock::new(settings.intent_defaults.clone())),
            relay_hub,
            link_service: Some(link_service),
            neighbors: None,
            dormant_neighborhoods: Default::default(),
            link_ui: Arc::default(),
            invite_left: false,
            pending_relay_url: settings.relay_url().unwrap_or_default(),
            pending_blossom_url: settings.blossom_url().unwrap_or_default(),
            aware_data_paths: settings.aware_data_paths,
            aware_slots,
            rev: 0,
            error: mesh_warning,
            identity,
            ble_enabled: false,
            wifi_aware_enabled: false,
            node_running: false,
            node_status: "fips node constructed (not started)".to_string(),
            rt: Some(rt),
            node: Some(node),
            node_live,
            loop_task: None,
            shutdown_tx: None,
            stopping: Arc::new(AtomicBool::new(false)),
            start_pending: false,
            content: Some(content),
            peer_cache,
            peer_feed,
            // Load once here; a missing file is an empty history, and an
            // unreadable one degrades to empty rather than failing the launch.
            attempt_store: Some(Arc::new(crate::attempt_store::AttemptStore::load(
                Path::new(data_dir),
            ))),
            public_nodes: Some(public_nodes),
            presence_wake,
        })
    }

    /// Build a fresh embedded fips node from the persisted identity. Called at
    /// construction and again on a BLE off→on cycle (run_rx_loop consumes the
    /// node, so re-enabling needs a new one).
    ///
    /// `wifi_aware` adds a UDP transport instance bound on the NDP interface —
    /// the Wi-Fi Aware bulk lane's data plane (docs/design/fips/wifi-aware-interop.md).
    /// Deliberately not Android-gated: the identical UDP path is the lane's
    /// dev/test stand-in on a plain LAN.
    /// `aware_slots` sizes the Aware UDP instance pool (see
    /// [`aware_udp_slots`]).
    fn build_node(data_dir: &str, wifi_aware: bool, aware_slots: u8) -> anyhow::Result<fips::Node> {
        // fips no longer reads a key from its config: the node runs as the
        // identity it is handed, Myco's persisted one.
        let nsec = identity_store::load_or_generate(Path::new(data_dir))?;
        let identity = fips::Identity::from_secret_str(&nsec)
            .map_err(|e| anyhow::anyhow!("stored fips identity unreadable: {e}"))?;
        let mut config = fips::Config::new();
        config.tun.enabled = false;
        // The built-in `.fips` responder runs, and Myco proxies to it.
        //
        // Android has no system DNS socket to point at the responder — the
        // VpnService aims the OS resolver into the tunnel, so queries surface
        // as IPv6/UDP packets on the app's own fd. Myco still owns the packet
        // plane, but it lifts the DNS payload out and forwards it here instead
        // of resolving in-app: answering a `<npub>.fips` query is what puts
        // that peer's public key in the node's identity cache, and the key
        // cannot be recovered from the mesh address.
        //
        // This is the inversion of the previous fix, not a regression of it.
        // Before, Myco answered and pushed identities *into* the node over a
        // channel that the responder's own start-up then overwrote — so the
        // responder had to be off. Now there is no app-owned channel to
        // clobber, and the responder being off is what would break warming.
        //
        // Port 0: the address is read back off the bound socket via
        // `dns_local_addr()`, so the kernel picks and nothing squats on 5354.
        config.dns.enabled = true;
        config.dns.port = Some(0);
        // The control socket is now load-bearing, not an operator convenience:
        // it carries peer state (`show_peers`, the 8s tick) and every
        // platform-discovered peer push (`connect`). Without it the Wi-Fi Aware
        // and AP lanes carry no peers at all.
        //
        // The default path resolves `/run/fips` → `$XDG_RUNTIME_DIR` → `/tmp`,
        // none of which an Android app UID can write, so it is pointed at
        // app-private storage. Verified on device under SELinux Enforcing: the
        // socket binds with the app's own `app_data_file` label, and a stale
        // file from a force-stop is removed and rebound on the next launch.
        config.node.control.enabled = true;
        config.node.control.socket_path = crate::control_client::socket_path(data_dir);
        Self::clear_control_socket(&config.node.control.socket_path);
        // On Android, configure a BLE transport instance so node.start() brings up
        // the AndroidIo backend (the Kotlin radio drives it via the injected
        // bridge). Host builds have no BLE backend, so this is Android-only.
        #[cfg(target_os = "android")]
        {
            config.transports.ble =
                fips::config::TransportInstances::Single(fips::config::BleConfig {
                    auto_connect: Some(true),
                    // BLE carries a peer only while no Wi-Fi Aware or LAN path
                    // is eligible. fips's path score is latency and loss —
                    // `etx × (1 + min_rtt/100)` — and on these phones BLE's
                    // base RTT (~30ms) sits within the switch margin of an
                    // Aware path, while an *idle* Aware data path answers
                    // probes at NAN discovery-window cadence (~400–500ms) and
                    // scores worse still. The score never sees the gap that
                    // matters, ~750 B/s against megabits, so a session that
                    // came up over BLE stayed there through every transfer.
                    // `backup` is fips's own escape hatch for exactly this
                    // (docs/design/fips-multi-path-switchover.md §8): a
                    // statement about the transport's purpose, not a rank.
                    // Path roles exist only on the multi-path branch; the
                    // feature is what lets this crate still build against
                    // fips master (see `Cargo.toml`).
                    #[cfg(feature = "fips-multipath")]
                    role: fips::config::TransportRole::Backup,
                    ..Default::default()
                });
        }
        // A USB transport, so a desktop (or another phone) that switches this
        // phone into accessory mode links with the node over the cable. The
        // phone is always the accessory here: the host role is the desktop's.
        // Nothing to configure — links arrive when a cable does.
        #[cfg(target_os = "android")]
        {
            config.transports.usb =
                fips::config::TransportInstances::Single(fips::config::UsbConfig::default());
        }
        // One UDP transport for the LAN/AP lane and a pool of them for Wi-Fi
        // Aware — see the instance constants at the top of this file for why
        // one socket cannot serve two lanes, nor two concurrent NDPs. UDP is
        // symmetric (no listener/dialer), fips-native, and reuses the proven
        // scoped-link-local path. Peers are supplied only by the platform peer
        // queue — UDP is not advertised on Nostr and no peer config points
        // here — so `offline_only` semantics survive.
        //
        // All of them are configured UNCONDITIONALLY on Android (like the BLE
        // transport above), not gated on the Aware toggle: the toggle then
        // controls only the Kotlin radio (whether peers get pushed), never the
        // node's transport set — so flipping Wi-Fi Aware never restarts the
        // node and never disrupts an active BLE link. That is also why the pool
        // is bound in full up front rather than grown as peers arrive: growing
        // it would mean rebuilding the node mid-session, which costs every live
        // link. For the same reason the pool size is read from disk here rather
        // than pushed live — a chipset report that arrives after the node is up
        // takes effect at the next start, not by restarting it under a working
        // mesh. `wifi_aware` still adds them on the host for the LAN-based
        // dev/test stand-in.
        if wifi_aware || cfg!(target_os = "android") {
            let udp = |port: u16| fips::config::UdpConfig {
                bind_addr: Some(format!("[::]:{port}")),
                ..Default::default()
            };
            let mut instances: std::collections::HashMap<String, fips::config::UdpConfig> =
                [(LAN_UDP_INSTANCE.to_string(), udp(LAN_UDP_PORT))]
                    .into_iter()
                    .collect();
            // As many as the chipset says it can carry — see `aware_udp_slots`.
            let slots = aware_slots;
            for (slot, instance) in AWARE_UDP_INSTANCES.iter().take(slots as usize).enumerate() {
                instances.insert(
                    (*instance).to_string(),
                    udp(AWARE_UDP_BASE_PORT + slot as u16),
                );
            }
            tracing::info!(
                slots,
                "Wi-Fi Aware UDP pool sized from the chipset's report"
            );
            // The internet lane for public mesh nodes (N10). Outbound-only:
            // it binds an ephemeral port and accepts no handshakes, because a
            // phone is never dialled from the internet and an open listener
            // would be one more thing to explain. Bound unconditionally like
            // the rest, so switching the feature never restarts the node; with
            // the feature off nothing is dialled over it and it carries nothing.
            // A backup role on a multi-path core: an internet path is the one
            // to use only when no radio or LAN path is eligible.
            instances.insert(
                crate::public_nodes::PUBLIC_UDP_INSTANCE.to_string(),
                fips::config::UdpConfig {
                    outbound_only: Some(true),
                    #[cfg(feature = "fips-multipath")]
                    role: fips::config::TransportRole::Backup,
                    ..Default::default()
                },
            );
            config.transports.udp = fips::config::TransportInstances::Named(instances);
        }
        fips::Node::with_identity(identity, config)
            .map_err(|e| anyhow::anyhow!("fips Node::with_identity failed: {e}"))
    }

    /// Unlink the control socket file before a node is built, so the next
    /// `ControlSocket::bind` inside `run_rx_loop` always gets the path.
    ///
    /// fips spawns its control accept loop from `run_rx_loop` without keeping
    /// the `JoinHandle`, so the previous node's accept task — and the
    /// `UnixListener` it owns — survives that node's teardown. `bind` treats a
    /// path that still answers `connect()` as "already in use" and refuses,
    /// which would leave the freshly started node with no control socket at all:
    /// no `show_peers`, no platform peer pushes, an empty Dev tab.
    ///
    /// Unlinking first leaves the orphan bound to an unnamed inode — unreachable
    /// by any new client, and harmless — while the new node binds a fresh one.
    /// Safe because Myco is a single process and the path is app-private, so the
    /// "someone else is listening" case `bind` guards against cannot arise; and
    /// because the only caller either has no node running yet (`try_new`) or has
    /// waited for the previous one to finish (`start_node`).
    fn clear_control_socket(socket_path: &str) {
        match std::fs::remove_file(socket_path) {
            Ok(()) => tracing::info!(path = socket_path, "removed the previous control socket"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                path = socket_path,
                error = %e,
                "could not remove the previous control socket; the node may fail to bind it"
            ),
        }
    }

    fn from_error(app_version: &str, msg: &str) -> Self {
        Self {
            app_version: app_version.to_string(),
            data_dir: String::new(),
            napplet_host: None,
            account: None,
            napplet_review: Arc::new(std::sync::Mutex::new(None)),
            napplet_updates: Default::default(),
            intent_defaults: Default::default(),
            relay_hub: Arc::new(std::sync::Mutex::new(None)),
            link_service: None,
            neighbors: None,
            dormant_neighborhoods: Default::default(),
            link_ui: Arc::default(),
            invite_left: false,
            rev: 0,
            error: msg.to_string(),
            pending_relay_url: String::new(),
            pending_blossom_url: String::new(),
            aware_data_paths: None,
            aware_slots: AWARE_UDP_DEFAULT_SLOTS,
            identity: IdentityView::default(),
            ble_enabled: false,
            wifi_aware_enabled: false,
            node_running: false,
            node_status: "error".to_string(),
            rt: None,
            node: None,
            node_live: Arc::new(AtomicBool::new(false)),
            loop_task: None,
            shutdown_tx: None,
            stopping: Arc::new(AtomicBool::new(false)),
            start_pending: false,
            content: None,
            peer_cache: Arc::new(std::sync::Mutex::new(Vec::new())),
            peer_feed: Arc::new(std::sync::Mutex::new(PeerFeedHealth::default())),
            // No valid data dir on this path, so there is nowhere to persist to.
            // Attempts still render live; they just do not survive a restart.
            attempt_store: None,
            public_nodes: None,
            presence_wake: Arc::default(),
        }
    }

    /// Reduce one action, mutating state and bumping `rev` for mutations.
    pub fn dispatch(&mut self, action: NativeAppAction) {
        match action {
            NativeAppAction::GetState => {} // pure read, no rev bump
            NativeAppAction::Tick => self.rev += 1,
            NativeAppAction::StartNode => {
                self.start_node();
                // The neighborhoods open with the node: updates and apps
                // arrive through them, and nothing else opens them until a
                // napplet asks.
                let _ = self.neighbors();
                self.rev += 1;
            }
            NativeAppAction::StopNode => {
                self.stop_node();
                // The app is going down or backgrounding the mesh: save the
                // cache indexes now, so the next launch rarely rebuilds one.
                if let (Some(content), Some(rt)) = (self.content.clone(), self.rt.as_ref()) {
                    rt.spawn(async move { content.save_cache_snapshots().await });
                }
                self.rev += 1;
            }
            NativeAppAction::SetBleEnabled { enabled } => {
                self.ble_enabled = enabled;
                // The radio itself lives in the Android foreground service
                // (P1 M4); here we record the master-switch intent the BLE
                // backend reads. On the host there is no BLE backend.
                self.node_status = if enabled {
                    "ble enabled".to_string()
                } else {
                    "ble disabled".to_string()
                };
                self.rev += 1;
            }
            NativeAppAction::SetWifiAwareEnabled { enabled } => {
                // Pure flag, like SetBleEnabled: the UDP transport is always
                // present on Android (see build_node), so the toggle only
                // records intent and gates the Kotlin radio (whether peers are
                // pushed). It never touches the node lifecycle — so enabling or
                // disabling Wi-Fi Aware cannot restart the node or drop an
                // active BLE link.
                self.wifi_aware_enabled = enabled;
                self.rev += 1;
            }
            NativeAppAction::OpenNsite { link } => {
                self.open_nsite(&link);
                self.rev += 1;
            }
            NativeAppAction::ImportNsite { dir } => {
                self.import_nsite(&dir);
                self.rev += 1;
            }
            NativeAppAction::AddToLibrary { link } => {
                if let (Some(content), Some(addr)) = (&self.content, nsite_deck::parse_link(&link))
                {
                    content.unforget_site(&addr);
                    content.add_to_library(&addr, None, crate::content::now_secs());
                }
                self.rev += 1;
            }
            NativeAppAction::RemoveFromLibrary { link } => {
                if let (Some(content), Some(addr)) = (&self.content, nsite_deck::parse_link(&link))
                {
                    content.remove_from_library(&addr);
                }
                self.rev += 1;
            }
            NativeAppAction::FetchNapplet { pointer } => {
                self.fetch_napplet(&pointer);
                self.rev += 1;
            }
            NativeAppAction::AcceptNappletUpdate { pointer, granted } => {
                self.accept_napplet_update(&pointer, granted);
                self.rev += 1;
            }
            NativeAppAction::InstallNapplet { pointer, granted } => {
                // The sheet stays up, "Adding…", until the bytes are in; the
                // install task closes it.
                self.install_napplet(&pointer, granted);
                self.rev += 1;
            }
            NativeAppAction::AccountLogout => {
                if let Some(account) = &self.account {
                    if let Err(e) = account.logout() {
                        self.error = format!("logout failed: {e}");
                    }
                }
                self.announce_identity();
                self.rev += 1;
            }
            NativeAppAction::AccountNewGuest => {
                if let Some(account) = &self.account {
                    if let Err(e) = account.new_guest() {
                        self.error = format!("could not create an identity: {e}");
                    }
                }
                self.announce_identity();
                self.rev += 1;
            }
            NativeAppAction::AccountLoginNsec { nsec } => {
                // A failure lands on the account view for the login sheet.
                if let Some(account) = &self.account {
                    let _ = account.login_nsec(&nsec);
                }
                self.announce_identity();
                self.rev += 1;
            }
            NativeAppAction::AccountLoginSigner { pubkey, package } => {
                if let Some(account) = &self.account {
                    let _ = account.login_signer(&pubkey, &package);
                }
                self.announce_identity();
                self.rev += 1;
            }
            NativeAppAction::AccountRefresh => {
                if let Some(account) = &self.account {
                    account.refresh();
                }
                self.rev += 1;
            }
            NativeAppAction::DismissNappletReview => {
                let closed = self.napplet_review.lock().unwrap().take();
                // A NAP-INTENT request may be waiting on this napplet's
                // install: added, it goes there; declined, it is resolved
                // without the recommendation.
                if let (Some(review), Some(host), Some(rt)) =
                    (closed, self.napplet_host.clone(), self.rt.as_ref())
                {
                    rt.spawn(async move { host.review_closed(&review.pointer).await });
                }
                self.rev += 1;
            }
            NativeAppAction::SetIntentDefault { archetype, handler } => {
                self.set_intent_default(&archetype, handler.as_deref());
                self.rev += 1;
            }
            NativeAppAction::AnswerIntentChooser {
                token,
                handler,
                always,
            } => {
                self.answer_intent_chooser(&token, handler.as_deref(), always);
                self.rev += 1;
            }
            NativeAppAction::CancelIntent { token } => {
                if let Some(host) = self.napplet_host.clone() {
                    host.fail_intent(&token, myco_napplet_runtime::nap::intent::USER_CANCELLED);
                }
            }
            NativeAppAction::ForgetNapplet { pointer } => {
                if let (Some(content), Ok(addr)) =
                    (&self.content, crate::napplet::NappletAddr::parse(&pointer))
                {
                    use nostr::nips::nip19::ToBech32;
                    let npub = addr.author.to_bech32().unwrap_or_default();
                    content.forget_napplet(&npub, addr.d_tag.as_deref());
                }
                self.rev += 1;
            }
            NativeAppAction::ForgetNsite { link } => {
                if let (Some(content), Some(addr)) = (&self.content, nsite_deck::parse_link(&link))
                {
                    content.forget_site(&addr);
                }
                self.rev += 1;
            }
            NativeAppAction::CheckNsiteUpdates { auto } => {
                self.check_updates(if auto {
                    crate::update_gate::CheckTrigger::Auto
                } else {
                    crate::update_gate::CheckTrigger::Manual
                });
                self.rev += 1;
            }
            NativeAppAction::WipeStores => {
                self.wipe_stores();
                self.rev += 1;
            }
            NativeAppAction::WipeCache => {
                self.wipe_cache();
                self.rev += 1;
            }
            NativeAppAction::ClearCache => {
                if let (Some(content), Some(rt)) = (self.content.clone(), self.rt.as_ref()) {
                    spawn_clear_cache(rt, content);
                }
                self.rev += 1;
            }
            NativeAppAction::SetCacheLimits {
                event_bytes,
                blob_bytes,
            } => {
                let mut settings = crate::settings_store::load(Path::new(&self.data_dir));
                settings.event_cache_bytes = Some(event_bytes);
                settings.blob_cache_bytes = Some(blob_bytes);
                let limits = settings.cache_limits();
                match crate::settings_store::save(Path::new(&self.data_dir), &settings) {
                    Ok(()) => {
                        if let (Some(content), Some(rt)) = (self.content.clone(), self.rt.as_ref())
                        {
                            rt.spawn(async move { content.set_cache_limits(limits).await });
                        }
                        tracing::info!(
                            events = limits.event_bytes,
                            blobs = limits.blob_bytes,
                            "settings: cache limits saved"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "settings: could not save the cache limits");
                        self.error = format!("Could not save the cache limits: {e}");
                    }
                }
                self.rev += 1;
            }
            NativeAppAction::SetOfflineOnly { enabled } => {
                if let Some(content) = &self.content {
                    content.set_offline_only(enabled);
                }
                self.rev += 1;
            }
            NativeAppAction::SetPublicNodesEnabled { enabled } => {
                if let Some(public_nodes) = &self.public_nodes {
                    match public_nodes.set_enabled(enabled) {
                        Ok(()) => tracing::info!(enabled, "settings: public mesh nodes"),
                        Err(e) => {
                            tracing::warn!(error = %e, "settings: could not save public mesh nodes");
                            self.error = format!("Could not save the public nodes setting: {e}");
                        }
                    }
                }
                self.rev += 1;
            }
            NativeAppAction::SetPublicNodeSelected { npub, selected } => {
                if let Some(public_nodes) = &self.public_nodes {
                    if let Err(e) = public_nodes.set_selected(&npub, selected) {
                        tracing::warn!(error = %e, "settings: could not save a public node choice");
                        self.error = format!("Could not save the public node choice: {e}");
                    }
                }
                self.rev += 1;
            }
            NativeAppAction::RefreshPublicNodes => {
                if let Some(public_nodes) = &self.public_nodes {
                    public_nodes.request_refresh();
                }
                self.rev += 1;
            }
            NativeAppAction::SetAppForeground { foreground } => {
                if let Some(public_nodes) = &self.public_nodes {
                    public_nodes.set_foreground(foreground);
                }
                if foreground {
                    self.presence_wake.notify_one();
                }
                self.rev += 1;
            }
            NativeAppAction::SetNappletGrant {
                pointer,
                domain,
                allowed,
            } => {
                self.set_napplet_grant(&pointer, &domain, allowed);
                self.rev += 1;
            }
            NativeAppAction::SetCustomRelay { url } => {
                let mut settings = crate::settings_store::load(Path::new(&self.data_dir));
                settings.custom_relay_url = Some(url.clone());
                match crate::settings_store::save(Path::new(&self.data_dir), &settings) {
                    // Takes effect at the next launch; the store in use right now
                    // does not change under the running content layer.
                    Ok(()) => {
                        self.pending_relay_url = settings.relay_url().unwrap_or_default();
                        tracing::info!(url, "settings: custom relay saved");
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "settings: could not save the custom relay");
                        self.error = format!("Could not save the relay setting: {e}");
                    }
                }
                self.rev += 1;
            }
            NativeAppAction::SetCustomBlossom { url } => {
                // Read-modify-write: the two settings share a file, so writing
                // one from a stale struct would silently clear the other.
                let mut settings = crate::settings_store::load(Path::new(&self.data_dir));
                settings.custom_blossom_url = Some(url.clone());
                match crate::settings_store::save(Path::new(&self.data_dir), &settings) {
                    Ok(()) => {
                        self.pending_blossom_url = settings.blossom_url().unwrap_or_default();
                        tracing::info!(url, "settings: custom blossom saved");
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "settings: could not save the custom blossom");
                        self.error = format!("Could not save the blob store setting: {e}");
                    }
                }
                self.rev += 1;
            }
            NativeAppAction::SetAwareDataPaths { count } => {
                // Nothing to write if the answer has not moved. Kotlin pushes
                // this on every launch it can read it, and a settings write per
                // launch buys nothing.
                if self.aware_data_paths == Some(count) {
                    return;
                }
                // Read-modify-write: the settings share a file, so writing one
                // from a stale struct would silently clear the others.
                let mut settings = crate::settings_store::load(Path::new(&self.data_dir));
                settings.aware_data_paths = Some(count);
                match crate::settings_store::save(Path::new(&self.data_dir), &settings) {
                    Ok(()) => {
                        self.aware_data_paths = Some(count);
                        tracing::info!(
                            count,
                            slots = aware_udp_slots(Some(count)),
                            "settings: Aware data-path capability saved; \
                             the pool is resized at the next node start"
                        );
                    }
                    Err(e) => {
                        // Not surfaced in `error`: the user can do nothing about
                        // it and the lane still works at the previous size.
                        tracing::warn!(error = %e, "settings: could not save the Aware capability");
                    }
                }
                self.rev += 1;
            }
            NativeAppAction::CreateNeighborhood { name, auto_accept } => {
                if let Some(n) = self.neighbors() {
                    if !name.trim().is_empty() {
                        n.create_local(&name, auto_accept);
                    }
                }
                self.rev += 1;
            }
            NativeAppAction::CreateLinkInvite {
                neighborhoods,
                from,
            } => {
                self.create_link_invite(neighborhoods, from);
                self.rev += 1;
            }
            NativeAppAction::ClearLinkInvite => {
                self.drop_shown_invite();
                self.rev += 1;
            }
            NativeAppAction::LinkInviteShared => {
                self.invite_left = true;
            }
            NativeAppAction::JoinLink {
                invite,
                accept,
                name,
            } => {
                self.join_link(invite, accept, name);
                self.rev += 1;
            }
            NativeAppAction::AnswerLinkNeighborhood {
                link_id,
                neighborhood,
                accept,
            } => {
                self.answer_link_neighborhood(&link_id, &neighborhood, accept);
                self.rev += 1;
            }
            NativeAppAction::ShareOnLink {
                link_id,
                neighborhood,
            } => {
                self.share_on_link(link_id, neighborhood);
                self.rev += 1;
            }
            NativeAppAction::EndLink { link_id } => {
                self.end_link(link_id);
                self.rev += 1;
            }
            NativeAppAction::SetNeighborhoodPolicy {
                neighborhood,
                publish_hops,
                backlog_hops,
                pass_on,
            } => {
                if let (Some(n), Some(id)) = (
                    self.neighbors(),
                    crate::neighbor::NeighborhoodId::from_hex(&neighborhood),
                ) {
                    n.set_policy(id, publish_hops, backlog_hops, pass_on);
                }
                self.rev += 1;
            }
            NativeAppAction::RenameNeighborhood { neighborhood, name } => {
                if let (Some(n), Some(id)) = (
                    self.neighbors(),
                    crate::neighbor::NeighborhoodId::from_hex(&neighborhood),
                ) {
                    n.rename(id, &name);
                }
                self.rev += 1;
            }
            NativeAppAction::LeaveNeighborhood { neighborhood } => {
                self.leave_neighborhood(&neighborhood);
                self.rev += 1;
            }
            NativeAppAction::DropFromLink {
                link_id,
                neighborhood,
            } => {
                self.drop_from_link(link_id, neighborhood);
                self.rev += 1;
            }
            NativeAppAction::SetNeighborhoodExtension {
                neighborhood,
                extension,
                share,
                enabled,
            } => {
                if let (Some(n), Some(id)) = (
                    self.neighbors(),
                    crate::neighbor::NeighborhoodId::from_hex(&neighborhood),
                ) {
                    n.set_extension(id, &extension, share, enabled);
                }
                self.rev += 1;
            }
            NativeAppAction::SetNearby { enabled } => {
                self.set_nearby(enabled);
                self.rev += 1;
            }
            NativeAppAction::NearbyHeard { secret } => {
                // One secret, or several comma-separated: the radio batches
                // what it heard so a flood of adverts is one dispatch.
                if let Some(svc) = &self.link_service {
                    let now = std::time::Instant::now();
                    for one in secret.split(',').take(64) {
                        let bytes = hex::decode(one.trim()).ok();
                        if let Some(Ok(secret)) =
                            bytes.map(<crate::neighbor::nearby::Secret>::try_from)
                        {
                            svc.nearby.hear(secret, now);
                        }
                    }
                }
                // Nothing on screen changes.
            }
            NativeAppAction::SetNeighborhoodBlobHops { neighborhood, hops } => {
                if let (Some(n), Some(id)) = (
                    self.neighbors(),
                    crate::neighbor::NeighborhoodId::from_hex(&neighborhood),
                ) {
                    n.set_blob_hops(id, hops);
                }
                self.rev += 1;
            }
        }
    }

    // --- neighborhoods ------------------------------------------------------

    /// The device's neighborhoods, building the napplet host (which owns
    /// them) on first use.
    fn neighbors(&mut self) -> Option<Arc<crate::neighbor::Neighbors>> {
        if self.neighbors.is_none() {
            let _ = self.napplet_context();
        }
        self.neighbors.clone()
    }

    /// The node stops or starts: nearby starts over, every ephemeral link
    /// gone. Peers are not told; they drop the link once it stays silent.
    fn forget_nearby(&self) {
        if let Some(svc) = &self.link_service {
            if let Some(ended) = crate::neighbor::nearby::end_all(svc) {
                tracing::info!(links = ended.len(), "node cycled: nearby forgotten");
                self.forget_nearby_content(svc);
            }
        }
    }

    /// The `nearby` neighborhood's content goes with its links, off the
    /// reducer thread.
    fn forget_nearby_content(&self, svc: &crate::neighbor::service::LinkService) {
        if let Some(rt) = self.rt.as_ref() {
            let svc = svc.clone();
            rt.spawn(async move { crate::neighbor::nearby::forget_content(&svc).await });
        }
    }

    /// Turn Nearby on or off. Off forgets the `nearby` neighborhood and
    /// ends every ephemeral link, telling the peers when they can be reached.
    fn set_nearby(&mut self, on: bool) {
        let (Some(svc), Some(n)) = (self.link_service.clone(), self.neighbors()) else {
            return;
        };
        n.set_nearby(on);
        if on {
            return;
        }
        let Some(ended) = crate::neighbor::nearby::end_all(&svc) else {
            return;
        };
        self.forget_nearby_content(&svc);
        if let Some(rt) = self.rt.as_ref() {
            for link in ended {
                rt.spawn(async move {
                    let _ =
                        crate::neighbor::service::call(&link, reqwest::Method::POST, "end", None)
                            .await;
                });
            }
        }
    }

    fn dormant_neighborhoods(&self) -> Arc<crate::neighbor::store::ReadView> {
        self.dormant_neighborhoods
            .lock()
            .unwrap()
            .read(&crate::neighbor::store::path(Path::new(&self.data_dir)))
    }

    fn neighborhoods_view(&self) -> crate::neighbor::view::NeighborhoodsView {
        let Some(svc) = &self.link_service else {
            return Default::default();
        };
        let live_records;
        let dormant;
        let (records, nearby_on) = match &self.neighbors {
            Some(n) => {
                live_records = n.records();
                (live_records.as_slice(), n.nearby_on())
            }
            // Not built yet: read what is on disk rather than build it from a
            // state read.
            None => {
                dormant = self.dormant_neighborhoods();
                (dormant.records.as_slice(), dormant.nearby_on)
            }
        };
        let mut view = crate::neighbor::view::build(records, &svc.links, nearby_on);
        if nearby_on {
            view.nearby.secret = self.nearby_secret();
        }
        let ui = self.link_ui.lock().unwrap();
        view.invite = ui.invite.clone();
        view.status = ui.status.clone();
        view
    }

    fn link_status(&self, status: impl Into<String>) {
        self.link_ui.lock().unwrap().status = status.into();
    }

    /// Take the shown invitation off the sheet and, unless it left the
    /// phone, revoke it: only a shown or sent invitation can be joined, not
    /// every one a sheet ever made while its ticks changed.
    fn drop_shown_invite(&mut self) {
        let shown = self.link_ui.lock().unwrap().invite.take();
        let left = std::mem::take(&mut self.invite_left);
        if left {
            return;
        }
        let (Some(svc), Some(offer)) = (
            self.link_service.as_ref(),
            shown
                .as_deref()
                .and_then(crate::neighbor::link::LinkOffer::decode),
        ) else {
            return;
        };
        svc.links.revoke(&offer.pk);
    }

    fn create_link_invite(&mut self, ids: Vec<String>, from: Option<String>) {
        self.drop_shown_invite();
        let (Some(svc), Some(n)) = (self.link_service.clone(), self.neighbors()) else {
            return;
        };
        let records = n.records();
        // `nearby` travels on ephemeral links only, never in an invitation.
        let shared: Vec<crate::neighbor::link::Shared> = ids
            .iter()
            .filter_map(|h| crate::neighbor::NeighborhoodId::from_hex(h))
            .filter(|id| *id != crate::neighbor::nearby::id())
            .filter_map(|id| records.iter().find(|r| r.id == id))
            .map(|r| crate::neighbor::link::Shared {
                id: r.id,
                name: r.name.clone(),
            })
            .collect();
        let offer = svc.invite_from(shared, crate::neighbor::link::INVITE_TTL_SECS, from);
        let mut ui = self.link_ui.lock().unwrap();
        ui.invite = Some(offer.encode());
        ui.status = String::new();
    }

    fn join_link(&mut self, invite: String, accept: Vec<String>, name: Option<String>) {
        let (Some(svc), Some(n), Some(rt)) = (
            self.link_service.clone(),
            self.neighbors(),
            self.rt.as_ref(),
        ) else {
            return;
        };
        let Some(offer) = crate::neighbor::link::LinkOffer::decode(&invite) else {
            self.link_status("That isn't a link invitation.");
            return;
        };
        let accept: Vec<crate::neighbor::NeighborhoodId> = accept
            .iter()
            .filter_map(|h| crate::neighbor::NeighborhoodId::from_hex(h))
            .collect();
        self.link_status("Linking…");
        let ui = self.link_ui.clone();
        rt.spawn(async move {
            // Our offer names our link URL, which contains the new link key.
            let ours = |pk: &str| svc.offer(pk);
            let status = match crate::neighbor::service::join(
                &svc.links,
                &offer,
                accept,
                &ours,
                name.as_deref(),
            )
            .await
            {
                Ok(link) => {
                    for shared in offer
                        .n
                        .iter()
                        .filter(|s| link.neighborhoods.contains(&s.id))
                    {
                        n.adopt(shared);
                    }
                    format!(
                        "Linked with {}.",
                        link.name.as_deref().unwrap_or("a new peer")
                    )
                }
                Err(e) => {
                    tracing::warn!(error = %e, "link join failed");
                    format!("Couldn't link: {e}")
                }
            };
            ui.lock().unwrap().status = status;
        });
    }

    fn answer_link_neighborhood(&mut self, link_id: &str, neighborhood: &str, accept: bool) {
        let (Some(svc), Some(n), Some(id)) = (
            self.link_service.clone(),
            self.neighbors(),
            crate::neighbor::NeighborhoodId::from_hex(neighborhood),
        ) else {
            return;
        };
        if let Some(shared) = svc.links.resolve_pending(link_id, id, accept) {
            if accept {
                n.adopt(&shared);
            }
        }
    }

    fn share_on_link(&mut self, link_id: String, neighborhood: String) {
        let (Some(svc), Some(n), Some(rt)) = (
            self.link_service.clone(),
            self.neighbors(),
            self.rt.as_ref(),
        ) else {
            return;
        };
        let Some(id) = crate::neighbor::NeighborhoodId::from_hex(&neighborhood) else {
            return;
        };
        if id == crate::neighbor::nearby::id() {
            return;
        }
        let Some(record) = n.records().into_iter().find(|r| r.id == id) else {
            return;
        };
        let Some(link) = svc.links.all().into_iter().find(|l| l.id == link_id) else {
            return;
        };
        // Carried on our side now; theirs once their user agrees.
        svc.links.set_neighborhoods(&link_id, &[id], &[]);
        let ui = self.link_ui.clone();
        rt.spawn(async move {
            let change = crate::neighbor::service::Change {
                add: vec![crate::neighbor::link::Shared {
                    id,
                    name: record.name.clone(),
                }],
                remove: Vec::new(),
            };
            let body = serde_json::to_value(&change).ok();
            let status = match crate::neighbor::service::call(
                &link,
                reqwest::Method::POST,
                "neighborhoods",
                body,
            )
            .await
            {
                Ok(r) if r.status().is_success() => {
                    format!("Offered {} — waiting for them.", record.name)
                }
                Ok(r) => format!("They refused ({}).", r.status()),
                Err(e) => format!("Couldn't reach them: {e}"),
            };
            ui.lock().unwrap().status = status;
        });
    }

    fn leave_neighborhood(&mut self, neighborhood: &str) {
        let (Some(svc), Some(n), Some(id)) = (
            self.link_service.clone(),
            self.neighbors(),
            crate::neighbor::NeighborhoodId::from_hex(neighborhood),
        ) else {
            return;
        };
        // `nearby` is turned off, not left: the Nearby switch does that.
        if id == crate::neighbor::nearby::id() {
            return;
        }
        let carrying: Vec<String> = svc.links.carrying(id).into_iter().map(|l| l.id).collect();
        for link_id in carrying {
            self.drop_from_link(link_id, neighborhood.to_string());
        }
        n.forget(id);
    }

    fn drop_from_link(&mut self, link_id: String, neighborhood: String) {
        let (Some(svc), Some(rt)) = (self.link_service.clone(), self.rt.as_ref()) else {
            return;
        };
        let Some(id) = crate::neighbor::NeighborhoodId::from_hex(&neighborhood) else {
            return;
        };
        let Some(link) = svc.links.all().into_iter().find(|l| l.id == link_id) else {
            return;
        };
        let left = svc
            .links
            .set_neighborhoods(&link_id, &[], &[id])
            .unwrap_or_default();
        // A connection exists through what it carries: with nothing left,
        // end it rather than keep a stranger "here now".
        if left.is_empty() && link.pending.is_empty() {
            self.end_link(link_id);
            return;
        }
        // Best effort: they also stop when we refuse their traffic for it.
        rt.spawn(async move {
            let change = crate::neighbor::service::Change {
                add: Vec::new(),
                remove: vec![id],
            };
            let body = serde_json::to_value(&change).ok();
            let _ =
                crate::neighbor::service::call(&link, reqwest::Method::POST, "neighborhoods", body)
                    .await;
        });
    }

    fn end_link(&mut self, link_id: String) {
        let (Some(svc), Some(rt)) = (self.link_service.clone(), self.rt.as_ref()) else {
            return;
        };
        let Some(link) = svc.links.all().into_iter().find(|l| l.id == link_id) else {
            return;
        };
        svc.links.end(&link_id);
        // Best effort: they learn now if reachable, otherwise when their
        // requests start being refused.
        rt.spawn(async move {
            let _ = crate::neighbor::service::call(&link, reqwest::Method::POST, "end", None).await;
        });
    }

    /// Spawn a sync-to-readiness for a pasted link / shared site (spawn-not-block;
    /// readiness is observed via `siteStatus` on `Tick`).
    fn open_nsite(&mut self, link: &str) {
        let Some(addr) = nsite_deck::parse_link(link) else {
            self.error = format!("unrecognized nsite link: {link}");
            return;
        };
        let (Some(content), Some(rt)) = (self.content.clone(), self.rt.as_ref()) else {
            return;
        };
        // Asked for by the user: a site they removed earlier may come back.
        content.unforget_site(&addr);
        rt.spawn(content.open_site(addr));
    }

    /// Spawn a dev side-load of a bundle directory.
    /// Allow or withdraw one capability for an installed napplet, and tell
    /// any open window of it.
    fn set_napplet_grant(&mut self, pointer: &str, domain: &str, allowed: bool) {
        use nostr::nips::nip19::ToBech32;
        if !myco_napplet_runtime::IMPLEMENTED_DOMAINS.contains(&domain)
            || myco_napplet_runtime::MANDATORY_DOMAINS.contains(&domain)
        {
            tracing::warn!(domain, "napplet grant: not a grantable domain");
            return;
        }
        let Ok(addr) = crate::napplet::NappletAddr::parse(pointer) else {
            tracing::warn!(pointer, "napplet grant: unreadable pointer");
            return;
        };
        let Some(content) = self.content.clone() else {
            return;
        };
        let npub = addr.author.to_bech32().unwrap_or_default();
        let Some(mut grants) = content.napplet_grants(&npub, addr.d_tag.as_deref()) else {
            tracing::warn!(pointer, "napplet grant: not installed");
            return;
        };
        // Moved between the two sets, not merely dropped from one: "off" is a
        // decision the next launch must respect, and only `denied` records it.
        grants.set(domain, allowed);
        tracing::info!(
            pointer,
            domain,
            allowed,
            "napplet grant changed on the sheet"
        );
        content.set_napplet_grants(&npub, addr.d_tag.as_deref(), grants.clone());
        if let (Some(host), Some(rt)) = (self.napplet_host.clone(), self.rt.as_ref()) {
            let author = addr.author;
            let d_tag = addr.d_tag.clone();
            rt.spawn(async move {
                host.apply_grants(&author, d_tag.as_deref(), grants.granted)
                    .await
            });
        }
    }

    /// The user chose — or cleared, with `None` — the default handler for an
    /// archetype. Only the user reaches this: Settings › Default apps and the
    /// chooser's "Always use this". Saved, live for the next invoke, and
    /// announced to open napplets as `intent.changed`.
    fn set_intent_default(&mut self, archetype: &str, handler: Option<&str>) {
        if !myco_napplet_runtime::manifest::is_slug(archetype) {
            tracing::warn!(archetype, "intent default: not an archetype slug");
            return;
        }
        let mut settings = crate::settings_store::load(Path::new(&self.data_dir));
        match handler.filter(|h| !h.is_empty()) {
            Some(key) => {
                settings
                    .intent_defaults
                    .insert(archetype.to_string(), key.to_string());
            }
            None => {
                settings.intent_defaults.remove(archetype);
            }
        }
        match crate::settings_store::save(Path::new(&self.data_dir), &settings) {
            Ok(()) => {
                *self.intent_defaults.write().unwrap() = settings.intent_defaults.clone();
                tracing::info!(archetype, ?handler, "settings: intent default saved");
            }
            Err(e) => {
                tracing::warn!(error = %e, "settings: could not save the intent default");
                self.error = format!("Could not save the default app: {e}");
                return;
            }
        }
        self.announce_intents();
    }

    /// The user answered an "open with…" chooser. "Always use this" records
    /// the pick as the archetype's default first, so the answer is routed
    /// under it and the next invoke asks nobody.
    fn answer_intent_chooser(&mut self, token: &str, handler: Option<&str>, always: bool) {
        let Some(host) = self.napplet_host.clone() else {
            return;
        };
        if always {
            if let (Some(key), Some(archetype)) = (handler, host.intent_chooser_archetype(token)) {
                self.set_intent_default(&archetype, Some(key));
            }
        }
        if !host.answer_intent_chooser(token, handler) {
            tracing::info!("intent chooser answered after it expired");
        }
    }

    /// Tell open napplets the intent catalog may have changed.
    fn announce_intents(&self) {
        if let (Some(host), Some(rt)) = (self.napplet_host.clone(), self.rt.as_ref()) {
            rt.spawn(async move { host.intents_changed().await });
        }
    }

    /// The Default apps rows for Settings.
    fn intent_views(&self) -> Vec<crate::intent::IntentArchetypeView> {
        let Some(content) = self.content.as_ref() else {
            return Vec::new();
        };
        let defaults = self.intent_defaults.read().unwrap().clone();
        crate::intent::archetype_views(&content.library_snapshot(), &defaults)
    }

    /// Everything needed to open a napplet, gathered under the runtime lock so
    /// the resolve itself can run **without** it.
    ///
    /// Grants are read from the Library here rather than accepted from the
    /// caller. The caller is an Activity, and an Activity can be started by an
    /// intent: taking a grant list across that boundary would let an inbound
    /// intent hand a napplet capabilities the user never approved. Install
    /// review and the sheet are the only writers, and this is the only reader.
    pub fn prepare_open_napplet(&mut self, pointer: &str) -> anyhow::Result<NappletOpenRequest> {
        use nostr::nips::nip19::ToBech32;
        let addr = crate::napplet::NappletAddr::parse(pointer)?;
        let content = self
            .content
            .clone()
            .ok_or_else(|| anyhow::anyhow!("content layer is not running"))?;
        let npub = addr.author.to_bech32().unwrap_or_default();
        let grants = crate::napplet::library_grants(&content, &npub, addr.d_tag.as_deref());
        let (host, rt) = self
            .napplet_context()
            .ok_or_else(|| anyhow::anyhow!("content layer is not running"))?;
        Ok(NappletOpenRequest {
            pointer: pointer.to_string(),
            addr,
            npub,
            grants,
            content,
            host,
            rt,
            updates: self.napplet_updates.clone(),
        })
    }

    /// Resolve a napplet and open a session — the lock-holding shape, for
    /// host tests and callers that already own the runtime. The FFI uses
    /// [`AppRuntime::prepare_open_napplet`] and runs the request with the
    /// lock released.
    pub fn open_napplet(&mut self, pointer: &str) -> anyhow::Result<crate::napplet::OpenedNapplet> {
        let request = self.prepare_open_napplet(pointer)?;
        let (opened, widened, _) = request.run()?;
        if widened {
            self.rev += 1;
        }
        Ok(opened)
    }

    /// The Library changed under an open (a widened grant); bump `rev` so the
    /// UI re-reads.
    pub fn note_library_changed(&mut self) {
        self.rev += 1;
    }

    /// Fetch a napplet online, verify it, and store it locally — without
    /// installing it or granting it anything.
    ///
    /// Spawn-not-block, like every other sync path: the FFI returns immediately
    /// and the result lands in state. What the napplet `requires` is what the
    /// review screen then asks about.
    fn fetch_napplet(&mut self, pointer: &str) {
        tracing::info!("fetching napplet {pointer}");

        // Every failure below ends up in front of the user. Returning quietly
        // would leave the Add sheet looking like it did nothing, which is
        // indistinguishable from a tap that never registered — and is exactly
        // how a broken fetch hides.
        let fail = |review: &Arc<std::sync::Mutex<Option<crate::napplet::NappletReview>>>,
                    pointer: &str,
                    message: String| {
            tracing::warn!("napplet {pointer}: {message}");
            *review.lock().unwrap() = Some(crate::napplet::NappletReview {
                pointer: pointer.to_string(),
                loading: false,
                installing: false,
                added: false,
                installed: false,
                ready: false,
                unreviewed: Vec::new(),
                update_available: false,
                already_installed: false,
                grants: Vec::new(),
                title: String::new(),
                description: String::new(),
                requires: Vec::new(),
                optional: Vec::new(),
                unsupported: Vec::new(),
                icon: None,
                error: message,
                intent_token: String::new(),
                manifest: None,
            });
        };

        let addr = match crate::napplet::NappletAddr::parse(pointer) {
            Ok(addr) => addr,
            Err(e) => {
                fail(&self.napplet_review, pointer, e.to_string());
                self.rev += 1;
                return;
            }
        };
        let Some(content) = self.content.clone() else {
            fail(
                &self.napplet_review,
                pointer,
                "the content layer is not running".to_string(),
            );
            self.rev += 1;
            return;
        };
        // Finding a napplet reads a manifest and nothing else, so it needs
        // no napplet host — only somewhere to run.
        let Some(rt) = self.rt.as_ref().map(|r| r.handle().clone()) else {
            fail(
                &self.napplet_review,
                pointer,
                "the content layer is not running".to_string(),
            );
            self.rev += 1;
            return;
        };
        // Open the screen now, in a loading state. The fetch tries several
        // relays and can take seconds; leaving the user on an unchanged grid
        // until it finishes reads as nothing having happened at all.
        let pointer = pointer.to_string();
        let review = self.napplet_review.clone();
        let neighborhoods = content.extension_source(crate::neighbor::extensions::NAPPLET_UPDATES);
        let store = content.relay();
        // Read before the spawn, as the update check does: offline-only is a
        // setting, and a fetch that starts under it does not get to consult
        // the internet because the switch moved while it was in flight.
        let offline_only = content.is_offline_only();
        // Whether it is already here is known before anything is fetched; what
        // it would add is not, so that waits for the manifest.
        let (installed, _) = crate::napplet::library_standing(&content, &addr, &[]);
        let ready = installed && crate::napplet::is_ready_here(&content, &addr);
        // The Library's name for it, for a sheet that has no manifest to
        // read one from: "Already installed" after a fetch that found nothing.
        let library_title = if installed {
            use nostr::nips::nip19::ToBech32;
            let npub = addr.author.to_bech32().unwrap_or_default();
            content
                .library_snapshot()
                .into_iter()
                .find(|i| {
                    i.kind == crate::content::LibraryKind::Napplet
                        && i.author_npub == npub
                        && i.d_tag == addr.d_tag
                })
                .map(|i| i.title)
                .unwrap_or_default()
        } else {
            String::new()
        };
        *review.lock().unwrap() = Some(crate::napplet::NappletReview {
            pointer: pointer.clone(),
            loading: true,
            installing: false,
            added: false,
            installed,
            ready,
            unreviewed: Vec::new(),
            update_available: false,
            already_installed: false,
            title: String::new(),
            description: String::new(),
            requires: Vec::new(),
            optional: Vec::new(),
            unsupported: Vec::new(),
            icon: None,
            grants: Vec::new(),
            error: String::new(),
            intent_token: String::new(),
            manifest: None,
        });

        rt.spawn(async move {
            let sources = napplet_sources(&addr, neighborhoods, store, offline_only);
            let mut found = Err(anyhow::anyhow!(if offline_only && sources.is_empty() {
                "Offline-only is on and nobody from your neighborhoods is nearby"
            } else {
                "no source had this napplet"
            }));
            // The manifest only — and its icon, for the sheet to show. The
            // app itself is not downloaded before the user says yes.
            let mut icon = None;
            for source in &sources {
                found = crate::napplet::fetch_manifest(&addr, source.as_ref()).await;
                if let Ok((event, _)) = &found {
                    icon = crate::napplet::fetch_icon(
                        event,
                        source.as_ref(),
                        content.cache_blobs().as_ref(),
                    )
                    .await;
                    break;
                }
            }
            // Verified bytes, kept as cache: a preview, not an install.
            if let Some(bytes) = &icon {
                if let Err(e) = content.cache_blobs().put(bytes).await {
                    tracing::debug!("napplet icon not cached: {e}");
                }
            }

            let outcome = match found {
                Ok((event, found)) => {
                    // Read now, not before the fetch: the Library can change
                    // while relays are tried. And before the manifest is
                    // kept below, so "newer than what is served" compares
                    // against what was here, not against itself.
                    let standing =
                        crate::napplet::review_standing(&content, &addr, &found.requires, &event)
                            .await;
                    // The manifest only, verified by `fetch_manifest`: the
                    // next look at this napplet finds it here. Its bytes still wait for the user's yes,
                    // and keeping it installs nothing — the Library is.
                    content.keep_seen([&event]);
                    let grants = crate::napplet::effective_grants(&found.requires);
                    let already_installed = standing.already_installed();
                    tracing::info!(
                        "found napplet {pointer}: requires {:?}, would grant {:?}",
                        found.requires,
                        grants
                    );
                    crate::napplet::NappletReview {
                        pointer: pointer.clone(),
                        loading: false,
                        installing: false,
                        added: false,
                        installed: standing.installed,
                        ready: standing.installed_ready,
                        unreviewed: standing.unreviewed,
                        update_available: standing.update_available,
                        already_installed,
                        title: found.title.unwrap_or_default(),
                        description: found.description.unwrap_or_default(),
                        requires: found.requires,
                        optional: found.optional,
                        unsupported: found.unsupported,
                        icon: icon.and(found.icon),
                        grants,
                        error: String::new(),
                        intent_token: String::new(),
                        manifest: Some(event),
                    }
                }
                Err(e) => {
                    tracing::warn!("could not find napplet {pointer}: {e}");
                    crate::napplet::NappletReview {
                        pointer: pointer.clone(),
                        loading: false,
                        installing: false,
                        added: false,
                        installed,
                        ready,
                        unreviewed: Vec::new(),
                        update_available: false,
                        // Nothing was found to compare, but it is installed
                        // and here: the person asking can still open it,
                        // which beats telling them it could not be found.
                        already_installed: installed && ready,
                        title: library_title,
                        description: String::new(),
                        requires: Vec::new(),
                        optional: Vec::new(),
                        unsupported: Vec::new(),
                        icon: None,
                        grants: Vec::new(),
                        error: e.to_string(),
                        intent_token: String::new(),
                        manifest: None,
                    }
                }
            };
            settle_napplet_review(&review, outcome);
        });
    }

    /// The user allowed what an update asks for, on the sheet over the
    /// napplet's window. Records the answer against the review the open left
    /// for this napplet — nothing else can be answered this way — and pushes
    /// the grants into the open window, which relaunches under them: its
    /// startup calls were refused, and a refused subscribe is not retried.
    fn accept_napplet_update(&mut self, pointer: &str, allowed: Vec<String>) {
        use nostr::nips::nip19::ToBech32;
        let Ok(addr) = crate::napplet::NappletAddr::parse(pointer) else {
            tracing::warn!("not a napplet pointer: {pointer}");
            return;
        };
        let Some(content) = self.content.clone() else {
            return;
        };
        let npub = addr.author.to_bech32().unwrap_or_default();
        let key = napplet_update_key(&npub, addr.d_tag.as_deref());
        let Some(review) = self.napplet_updates.lock().unwrap().remove(&key) else {
            tracing::warn!("update review answered for {pointer} with none pending");
            return;
        };
        // Removed meanwhile: the answer must not bring it back.
        let Some(current) = content.napplet_grants(&npub, addr.d_tag.as_deref()) else {
            return;
        };
        let answered = answered_update(&review, current, allowed);
        tracing::info!(
            napplet = %addr.d_tag.as_deref().unwrap_or("<root>"),
            granted = ?answered.granted,
            denied = ?answered.denied,
            reviewed = ?answered.reviewed,
            "update review answered"
        );
        let granted = answered.granted.clone();
        if !content.record_napplet_update_review(&npub, addr.d_tag.as_deref(), answered) {
            return;
        }
        if let (Some(host), Some(rt)) = (self.napplet_host.clone(), self.rt.as_ref()) {
            let author = addr.author;
            let d_tag = addr.d_tag.clone();
            rt.spawn(async move { host.apply_grants(&author, d_tag.as_deref(), granted).await });
        }
    }

    /// The user said yes: download the reviewed napplet's bytes, verify them
    /// against the manifest they reviewed, and only then record the grants and
    /// pin it to the Library. The sheet shows "Adding…" meanwhile; when the
    /// app lands it stays up as "added", offering to open it, until the user
    /// closes it. A failed download turns it into the error screen.
    fn install_napplet(&mut self, pointer: &str, granted: Vec<String>) {
        use nostr::nips::nip19::ToBech32;
        let Ok(addr) = crate::napplet::NappletAddr::parse(pointer) else {
            tracing::warn!("not a napplet pointer: {pointer}");
            return;
        };
        let Some(content) = self.content.clone() else {
            return;
        };
        let Some((host, rt)) = self.napplet_context() else {
            return;
        };

        // What review showed: the manifest it ran on, the title, and the
        // declared `requires`. Without the title the Library falls back to
        // the `d` tag, so "DingDong" shows up as "dingdong". The requires list
        // is what this install *reviewed*: a later version declaring more
        // comes back through the sheet rather than being granted at open.
        let reviewed = {
            let slot = self.napplet_review.lock().unwrap();
            let Some(review) = slot.as_ref().filter(|r| r.pointer == pointer) else {
                tracing::warn!("install for {pointer} with no review open");
                return;
            };
            // A second tap while the first download runs, or after it landed.
            if review.installing || review.added {
                return;
            }
            review.clone()
        };
        // Already installed, and nothing new to agree to: the grants the user
        // has switched on or off since stay exactly as they are — the sheet's
        // defaults must not overwrite them. What is left to do is the
        // download, which is how "Not on this phone — hold to reload" (and a
        // newer version with the same permissions) lands.
        let keep_grants = reviewed.installed && reviewed.unreviewed.is_empty();
        let denied = switched_off(&reviewed.grants, &granted);
        let record = Install {
            npub: addr.author.to_bech32().unwrap_or_default(),
            d_tag: addr.d_tag.clone(),
            title: Some(reviewed.title.clone()).filter(|t| !t.is_empty()),
            shell_host: myco_napplet_runtime::host::shell_host(
                &addr.author.to_bytes(),
                addr.d_tag.as_deref(),
            ),
            granted,
            denied,
            requires: reviewed.requires.clone(),
            pointer: pointer.to_string(),
            archetypes: reviewed
                .manifest
                .as_ref()
                .and_then(|m| myco_napplet_runtime::NappletManifest::from_event(m.clone()).ok())
                .map(|m| crate::content::LibraryArchetype::of_manifest(&m)),
        };

        // No manifest: nothing to download, and no answer to record. An
        // update that declares more than was reviewed no longer comes through
        // this slot — its review is drawn over the napplet's window and
        // answered by `AcceptNappletUpdate` — so all that is left is to close
        // the sheet, leaving the Library as it was.
        let Some(manifest) = reviewed.manifest.clone() else {
            if !keep_grants {
                tracing::warn!("install for {pointer} with no manifest reviewed; nothing recorded");
            }
            clear_napplet_review(&self.napplet_review, pointer);
            return;
        };

        if let Some(review) = self
            .napplet_review
            .lock()
            .unwrap()
            .as_mut()
            .filter(|r| r.pointer == pointer)
        {
            review.installing = true;
        }
        let neighborhoods = content.extension_source(crate::neighbor::extensions::NAPPLET_UPDATES);
        let store = content.relay();
        let offline_only = content.is_offline_only();
        let review = self.napplet_review.clone();

        rt.spawn(async move {
            let sources = napplet_sources(&addr, neighborhoods, store, offline_only);
            let mut ingested = Err(anyhow::anyhow!("no source had this napplet"));
            for source in &sources {
                ingested = host.ingest_event(manifest.clone(), source.as_ref()).await;
                if ingested.is_ok() {
                    break;
                }
            }
            let outcome = match ingested {
                Ok(_) => {
                    if keep_grants {
                        tracing::info!("{} downloaded again; grants kept", record.pointer);
                    } else {
                        record.apply(&content);
                    }
                    Ok(())
                }
                Err(e) => {
                    tracing::warn!("could not download napplet {}: {e}", record.pointer);
                    Err(e.to_string())
                }
            };
            settle_napplet_install(&review, reviewed, outcome);
            content.refresh_napplet_status().await;
        });
    }

    /// Start an update check of installed nsites and napplets, if the throttle
    /// lets `trigger` through (`update_gate.rs`). Non-blocking: the check is
    /// spawned. Nothing happens without the content layer.
    fn check_updates(&mut self, trigger: crate::update_gate::CheckTrigger) {
        let (Some(content), Some(rt)) = (self.content.clone(), self.rt.as_ref()) else {
            return;
        };
        let rt = rt.handle().clone();
        // Gate first: a throttled trigger must not stand up the napplet host
        // (or generate a user key) for nothing.
        let Some(in_flight) = content.begin_update_check(trigger) else {
            return;
        };
        // Napplets ride the same check when any are installed — the host is
        // only stood up (and a user key only generated) when there is one to
        // check.
        let napplets = self.napplet_refresh_targets();
        let host = if napplets.is_empty() {
            None
        } else {
            self.napplet_context().map(|(host, _)| host)
        };
        // Napplet authors publish to public relays, so offline-only has
        // nowhere to ask: counted as checked, none updated. Neighbors share
        // their updates through `napplet-updates` on their own; pinning one
        // found here shares it the same way.
        let offline_only = content.is_offline_only();
        let statuses = content.clone();
        let napplet_check = async move {
            let host = host?;
            if offline_only {
                return Some((0, napplets.len()));
            }
            let (updated, checked) = crate::napplet::refresh_all(&host, &napplets).await;
            // The tiles read the served version's icon hash from the status:
            // recomputed now, as an update from a neighborhood does.
            if !updated.is_empty() {
                statuses.refresh_napplet_status().await;
            }
            Some((updated.len(), checked))
        };
        rt.spawn(content.check_updates_with(in_flight, napplet_check));
    }

    /// The installed napplets an update check should ask about, as addresses
    /// — from the pointer each was added by (its relay hints included), or
    /// the `(author, d)` pair when there was none.
    fn napplet_refresh_targets(&self) -> Vec<crate::napplet::NappletAddr> {
        let Some(content) = self.content.as_ref() else {
            return Vec::new();
        };
        content
            .library_snapshot()
            .into_iter()
            .filter(|i| i.kind == crate::content::LibraryKind::Napplet)
            .filter_map(|i| {
                let pointer = if i.pointer.is_empty() {
                    match &i.d_tag {
                        Some(d) => format!("{}:{d}", i.author_npub),
                        None => i.author_npub.clone(),
                    }
                } else {
                    i.pointer.clone()
                };
                crate::napplet::NappletAddr::parse(&pointer).ok()
            })
            .collect()
    }

    fn import_nsite(&mut self, dir: &str) {
        let (Some(content), Some(rt)) = (self.content.clone(), self.rt.as_ref()) else {
            return;
        };
        let dir = dir.to_string();
        rt.spawn(async move {
            match content.import_dir(Path::new(&dir)).await {
                Ok(outcome) => tracing::info!(?outcome, dir, "imported nsite bundle"),
                Err(e) => tracing::error!(error = %e, dir, "import nsite failed"),
            }
        });
    }

    /// Clear local content. Blocks (it is fast: clear maps + remove files) so the
    /// next `state()` reflects the empty stores immediately.
    fn wipe_stores(&mut self) {
        let (Some(content), Some(rt)) = (self.content.clone(), self.rt.as_ref()) else {
            return;
        };
        if let Err(e) = rt.block_on(content.wipe()) {
            self.error = format!("wipe failed: {e}");
        }
        spawn_clear_cache(rt, content);
    }

    /// Clear cached content but preserve pinned nsites (the "delete cache" half of
    /// Settings → Storage). Blocks like `wipe_stores` so the next `state()` reflects
    /// the reclaimed space immediately.
    fn wipe_cache(&mut self) {
        let (Some(content), Some(rt)) = (self.content.clone(), self.rt.as_ref()) else {
            return;
        };
        // The user's own profile and relay list are kept.
        let keep_author = self.account.as_ref().and_then(|a| a.public_key());
        if let Err(e) = rt.block_on(content.wipe_cache(keep_author)) {
            self.error = format!("cache wipe failed: {e}");
        }
        // What only passed through goes too — "Clear local database" is a privacy
        // control — but off this thread: it can be the whole blob budget.
        spawn_clear_cache(rt, content);
    }

    /// The content layer + a Tokio handle, for the out-of-band `gatewayGet` JNI
    /// path (cloned out so the gateway serves without holding the runtime mutex).
    pub fn gateway_context(&self) -> Option<(Arc<Content>, tokio::runtime::Handle)> {
        let content = self.content.clone()?;
        let handle = self.rt.as_ref()?.handle().clone();
        Some((content, handle))
    }

    /// The napplet host, over this device's relay and Blossom store, plus the
    /// Tokio handle to resolve on.
    ///
    /// Built on first use rather than at startup: a device that never opens a
    /// napplet never pays for one, and the host holds nothing but the two seams
    /// and its open sessions.
    /// The update extensions, both ways: an installed napplet pinned at a
    /// newer version, or a Library nsite activated at one, is shared into the
    /// neighborhoods; one a linked peer shares is fetched from that
    /// neighborhood if installed here and newer. See
    /// [`crate::neighbor::updates`].
    fn wire_updates(
        handle: &tokio::runtime::Handle,
        content: &Arc<crate::content::Content>,
        neighbors: &Arc<crate::neighbor::Neighbors>,
    ) {
        use crate::neighbor::extensions::{MYCO_RELEASE, NAPPLET_UPDATES, NSITE_UPDATES};
        neighbors.set_kept_blobs(content.blobs());
        // Only napplets in the Library: one merely cached here is not
        // exposed.
        let library = Arc::downgrade(content);
        neighbors.set_held(crate::neighbor::updates::HeldNapplets {
            relay: content.cache_relay(),
            blobs: content.cache_blobs(),
            installed: Arc::new(move || {
                let Some(content) = library.upgrade() else {
                    return Vec::new();
                };
                content
                    .library_snapshot()
                    .into_iter()
                    .filter(|i| i.kind == crate::content::LibraryKind::Napplet)
                    .filter_map(|i| {
                        let author = nostr::PublicKey::parse(&i.author_npub).ok()?;
                        Some((author, i.d_tag))
                    })
                    .collect()
            }),
        });
        // Where each extension's apps are looked for: opening a site,
        // installing a napplet, carrying the release APK.
        for extension in [MYCO_RELEASE, NAPPLET_UPDATES, NSITE_UPDATES] {
            content.set_extension_source(
                extension,
                Arc::new(crate::neighbor::updates::ExtensionSource {
                    neighbors: Arc::downgrade(neighbors),
                    extension,
                }),
            );
        }

        // A release: the file events with the APK, then the announcement.
        let mut releases = content.release_updates();
        let sharing = Arc::downgrade(neighbors);
        handle.spawn(async move {
            loop {
                let (announcement, files, sha256) = match releases.recv().await {
                    Ok(r) => r,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                let Some(neighbors) = sharing.upgrade() else {
                    return;
                };
                for file in files {
                    neighbors
                        .share_update(MYCO_RELEASE, file, std::slice::from_ref(&sha256))
                        .await;
                }
                neighbors
                    .share_update(MYCO_RELEASE, announcement, &[])
                    .await;
            }
        });

        // Sharing: one task per extension, each turning a manifest into the
        // files it names.
        fn napplet_files(manifest: &nostr::Event) -> Option<Vec<String>> {
            let parsed =
                myco_napplet_runtime::NappletManifest::from_event(manifest.clone()).ok()?;
            let mut files = vec![parsed.artifact];
            files.extend(parsed.icon.map(|i| i.sha256));
            Some(files)
        }
        fn site_files(manifest: &nostr::Event) -> Option<Vec<String>> {
            let parsed = nsite_deck::Manifest::from_event(manifest.clone()).ok()?;
            let mut files: Vec<String> = parsed.blob_hashes().map(str::to_string).collect();
            files.sort();
            files.dedup();
            Some(files)
        }
        type Files = fn(&nostr::Event) -> Option<Vec<String>>;
        let feeds: [(
            tokio::sync::broadcast::Receiver<nostr::Event>,
            &'static str,
            Files,
        ); 2] = [
            (content.napplet_updates(), NAPPLET_UPDATES, napplet_files),
            (content.site_updates(), NSITE_UPDATES, site_files),
        ];
        for (mut updates, extension, files_of) in feeds {
            let sharing = Arc::downgrade(neighbors);
            handle.spawn(async move {
                loop {
                    let manifest = match updates.recv().await {
                        Ok(m) => m,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    };
                    let Some(neighbors) = sharing.upgrade() else {
                        return;
                    };
                    let Some(files) = files_of(&manifest) else {
                        continue;
                    };
                    neighbors.share_update(extension, manifest, &files).await;
                }
            });
        }

        // Receiving: started on the runtime, where its standing
        // subscriptions run.
        let _entered = handle.enter();
        let content = content.clone();
        let receiving = Arc::downgrade(neighbors);
        neighbors.on_update(Arc::new(move |n, extension, manifest| {
            let Some(neighbors) = receiving.upgrade() else {
                return;
            };
            let content = content.clone();
            tokio::spawn(async move {
                let source: Arc<dyn nsite_deck::PeerSource> =
                    Arc::new(crate::neighbor::updates::NeighborhoodSource { neighbors, n });
                let id = manifest.id;
                if extension == MYCO_RELEASE {
                    // Kept for the release check; the APK is fetched from the
                    // neighborhoods when the phone carries the update.
                    if crate::release_apk::is_release_event(&manifest) {
                        let kept = content.relay().publish(manifest).await.is_ok();
                        tracing::info!(event = %id, kept, "release event from a neighborhood");
                    }
                    return;
                }
                if extension == NSITE_UPDATES {
                    let activated = content.apply_site_update(manifest, source).await;
                    tracing::info!(event = %id, activated, "nsite update from a neighborhood");
                    return;
                }
                // Once pinned, this device shares it onward itself.
                let mut sources = vec![source];
                sources.extend(
                    content.fallback_sources(Some(myco_napplet_runtime::nap::resource::MAX_BYTES)),
                );
                let outcome = content.handle_napplet_manifest(manifest, &sources).await;
                tracing::info!(event = %id, ?outcome, "napplet update from a neighborhood");
            });
        }));
    }

    /// The neighborhoods and a runtime handle to drive them on, for a JNI
    /// call that must not hold the app lock while it works (Nearby's file
    /// share: reading a file, fetching one over a link). `None` before the
    /// content layer is up.
    pub fn neighbors_context(
        &mut self,
    ) -> Option<(Arc<crate::neighbor::Neighbors>, tokio::runtime::Handle)> {
        let handle = self.rt.as_ref()?.handle().clone();
        Some((self.neighbors()?, handle))
    }

    /// The napplet host, if one was made; never makes one.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn napplet_host(&self) -> Option<Arc<crate::napplet::NappletHost>> {
        self.napplet_host.clone()
    }

    pub fn napplet_context(
        &mut self,
    ) -> Option<(Arc<crate::napplet::NappletHost>, tokio::runtime::Handle)> {
        let handle = self.rt.as_ref()?.handle().clone();
        if self.napplet_host.is_none() {
            let content = self.content.as_ref()?;
            // The signer reads the account's slot per call: a login or logout
            // reaches open napplets on their next call, and while logged out
            // every identity call is refused.
            let account = self.account.as_ref()?;
            let signer = Arc::new(crate::user_key::UserSigner::new(
                account.slot(),
                account.bridge(),
            ));

            // NAP-NEIGHBOR: neighborhoods keep their events here, apart from
            // the user's own relay: one store per neighborhood.
            let neighborhood_stores: Arc<dyn crate::neighbor::data::EventStores> =
                Arc::new(crate::neighbor::data::LmdbStores::open(
                    Path::new(&self.data_dir).join("neighborhood-relay"),
                    &Path::new(&self.data_dir).join(crate::neighbor::data::SCOPES_FILE),
                ));

            let neighborhood_fs = match myco_blossom::FsBlobStore::open(
                Path::new(&self.data_dir).join("neighborhood-blobs"),
            ) {
                Ok(store) => Some(Arc::new(store)),
                Err(e) => {
                    tracing::warn!(error = %e, "neighborhood blob store unavailable");
                    None
                }
            };
            let neighborhood_blobs: Arc<dyn nsite_deck::BlobStore> = match &neighborhood_fs {
                Some(store) => store.clone(),
                None => Arc::new(crate::neighbor::data::NoBlobs),
            };
            // What leaves every neighborhood is deleted, not only hidden.
            let neighborhood_prune = Arc::new(crate::neighbor::data::StorePrune {
                blobs: neighborhood_fs,
            });

            let neighbors = Arc::new(crate::neighbor::Neighbors::open(
                Path::new(&self.data_dir),
                crate::neighbor::Seams {
                    peers: Arc::new(crate::neighbor::LinkPeers(
                        self.link_service.as_ref().map(|s| s.links.clone()),
                    )),
                    asker: Arc::new(crate::neighbor::NoAsker),
                    scoped_stores: neighborhood_stores,
                    scoped_blobs: neighborhood_blobs,
                    links: self.link_service.as_ref().map(|s| s.links.clone()),
                },
            ));
            neighbors.set_prune(neighborhood_prune);
            neighbors.set_runtime(handle.clone());
            // Nearby starts over with every launch: ephemeral links are never
            // kept, so whatever its store still holds was carried on links a
            // killed process left behind.
            {
                let neighbors = neighbors.clone();
                handle.spawn(async move {
                    neighbors
                        .forget_content(crate::neighbor::nearby::id())
                        .await
                });
            }
            self.neighbors = Some(neighbors.clone());
            // The link relay can answer now.
            if let Some(svc) = &self.link_service {
                let _ = svc.neighbors.set(neighbors.clone());
            }
            Self::wire_updates(&handle, content, &neighbors);

            let outbox = Arc::new(crate::outbox::OutboxService::new(
                content.relay(),
                self.relay_hub.clone(),
                content.clone(),
            ));

            // NAP-UPLOAD: signs as the same user, finds their servers through
            // the same outbox lanes.
            let uploads = Arc::new(crate::blossom_upload::BlossomUploader::new(
                content.clone(),
                signer.clone(),
                outbox.clone(),
                outbox.clone(),
            ));

            // NAP-WEBRTC plans signaling relays through the same outbox.
            let webrtc_outbox: Arc<dyn myco_napplet_runtime::OutboxResolver> = outbox.clone();

            // NAP-CVM: ContextVM servers over the shared relay pool, under
            // offline-only and the private-address check. Discovery reads the
            // user's own relays too, as the outbox holds them.
            let cvm = Arc::new(myco_napplet_runtime::nap::cvm::Cvm::new(Arc::new(
                crate::cvm_relays::PoolCvmRelays::new(
                    content.clone(),
                    signer.clone(),
                    outbox.clone(),
                )
                .wraps_only(),
            )));

            let host = Arc::new(
                crate::napplet::NappletHost::new(myco_napplet_runtime::dispatch::NapContext {
                    signer: signer.clone(),
                    relay: content.relay(),
                    // NAP-RELAY's publish, NAP-OUTBOX's lanes and plans: one
                    // service, so the pool, offline-only and the internet
                    // breaker are decided in one place.
                    sink: outbox.clone(),
                    // NAP-NEIGHBOR: nothing a napplet asks to change goes
                    // through until the shell can ask.
                    neighbor: neighbors.clone(),
                    outbox: outbox.clone(),
                    lanes: outbox,
                    // A blob a napplet fetches from elsewhere is cached, not
                    // kept; reads still see the local Blossom.
                    blobs: content.cache_blobs(),
                    // `resource.keep` writes here: the configured Blossom.
                    kept_blobs: content.blobs(),
                    fetcher: Arc::new(crate::napplet::BlossomFetcher::new(content.clone())),
                    // NAP-RESOURCE's `https:`: the open web, under offline-only
                    // and the private-address check at the dial. The account's
                    // fetcher, so the device has one in-flight limit, not two.
                    https: account.https(),
                    https_memory: Arc::default(),
                    local_uploads: Arc::default(),
                    cvm,
                    // NAP-WEBRTC: webrtc-rs peer connections, signaling on
                    // the user's relays through the shared pool, under
                    // offline-only like every other relay dial.
                    webrtc: Arc::new(myco_napplet_runtime::nap::webrtc::Webrtc::new(Arc::new(
                        crate::webrtc::CoreWebrtc::new(
                            Arc::new(crate::cvm_relays::PoolCvmRelays::new(
                                content.clone(),
                                signer.clone(),
                                webrtc_outbox.clone(),
                            )),
                            Some(webrtc_outbox),
                            Vec::new(),
                            crate::webrtc::DEFAULT_STUN
                                .iter()
                                .map(|s| s.to_string())
                                .collect(),
                        )
                        // ICE over the mesh too: a candidate on the node's
                        // fd address, through the userspace stack.
                        .with_mesh(Arc::new(|| crate::mesh_net::stack().cloned()))
                        // And inside a neighborhood, when a napplet names
                        // one: no relay at all.
                        .with_neighbors(neighbors.clone()),
                    ))),
                    // NAP-INTENT's catalog: the Library, and the user's
                    // defaults.
                    intents: Arc::new(crate::intent::LibraryIntents::new(
                        content.clone(),
                        self.intent_defaults.clone(),
                    )),
                    uploads,
                })
                // Served versions come from the content layer's pins, so a
                // newer manifest with no blob behind it cannot displace the
                // one that opens.
                .with_manifests(content.clone())
                // Installs and updates keep the napplet's files locally.
                .with_kept_blobs(content.blobs())
                // NAP-LINK never stacks a second review on the one showing.
                .with_review_slot(self.napplet_review.clone())
                // NAP-INTENT's recommended handlers are looked up where a
                // review would look for them.
                .with_hint_resolver(Arc::new(HintSources {
                    content: content.clone(),
                }))
                // A napplet reaching for Nearby with the mesh off: its window
                // offers to turn the mesh on.
                .with_mesh_watch(crate::napplet::MeshWatch {
                    neighbors: neighbors.clone(),
                    node_live: self.node_live.clone(),
                }),
            );

            // Feed every accepted event to open napplets' subscriptions — this
            // device's own publishes and anything a peer carried here. Without
            // it a subscription only ever sees what was already stored when it
            // was made, which is a query, not a subscription.
            if let Some(hub) = self.relay_hub.lock().unwrap().clone() {
                let mut live = hub.live_events();
                let pump = host.clone();
                handle.spawn(async move {
                    loop {
                        match live.recv().await {
                            Ok(event) => pump.on_event(event).await,
                            // Lagged: this consumer fell behind and the channel
                            // dropped events for it. Keep going — missing some
                            // deliveries beats ending the pump and missing all
                            // of them.
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                tracing::warn!(
                                    dropped = n,
                                    "napplet delivery fell behind the live bus"
                                );
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
            }

            // The intent catalog is the Library: a write may change what an
            // archetype resolves to, and open napplets hear `intent.changed`.
            {
                let changed = content.library_changed();
                let host = Arc::downgrade(&host);
                handle.spawn(async move {
                    loop {
                        changed.notified().await;
                        let Some(host) = host.upgrade() else { break };
                        host.intents_changed().await;
                    }
                });
            }

            self.napplet_host = Some(host);
        }
        Some((self.napplet_host.clone()?, handle))
    }

    /// Push the current user to open napplets (`identity.changed`). Sent on
    /// every account action, whether or not the user actually changed: a
    /// repeat of the same pubkey is harmless, a missed change is not.
    fn announce_identity(&self) {
        let (Some(host), Some(rt), Some(account)) = (
            self.napplet_host.clone(),
            self.rt.as_ref(),
            self.account.as_ref(),
        ) else {
            return;
        };
        let pubkey = account.view().pubkey_hex;
        rt.spawn(async move { host.identity_changed(&pubkey).await });
    }

    /// The nearby secret to advertise over BLE (8 hex chars), or empty while
    /// Nearby is off. Its own JNI call (`nearbySecret`), so the beacon polling
    /// it every 2 s doesn't build and parse the whole state.
    pub fn nearby_secret(&self) -> String {
        let Some(svc) = &self.link_service else {
            return String::new();
        };
        let on = match &self.neighbors {
            Some(n) => n.nearby_on(),
            None => self.dormant_neighborhoods().nearby_on,
        };
        if !on {
            return String::new();
        }
        hex::encode(svc.nearby.secret(std::time::Instant::now()))
    }

    /// The logged-in secret as `nsec1…`, for the Account page's reveal —
    /// the one path by which the user key leaves Rust. `None` while logged
    /// out.
    pub fn reveal_nsec(&self) -> Option<String> {
        self.account.as_ref()?.reveal_nsec()
    }

    /// The signer-app request queue and a Tokio handle to wait on it with,
    /// for the JNI pump (`signerNextRequest` / `signerRespond`). Cloned out so
    /// the long poll never holds the runtime lock.
    pub fn signer_context(
        &self,
    ) -> Option<(
        Arc<crate::external_signer::SignerBridge>,
        tokio::runtime::Handle,
    )> {
        Some((
            self.account.as_ref()?.bridge(),
            self.rt.as_ref()?.handle().clone(),
        ))
    }

    /// The account's avatar bytes (JPEG or whatever the profile names), for
    /// the Settings header. Empty while there is none.
    pub fn account_avatar(&self) -> Option<Arc<Vec<u8>>> {
        self.account.as_ref()?.avatar()
    }

    fn start_node(&mut self) {
        // A loop task that has already finished on its own — `node.start()`
        // failed, or the packet channel closed — otherwise leaves
        // `node_running` stuck true and the mesh permanently down, with no way
        // back short of a process restart. Treat it as stopped so this call can
        // rebuild. The task tears its own node down before returning, so there
        // is nothing left running to collide with.
        if self.node_running && self.loop_task.as_ref().is_some_and(|t| t.is_finished()) {
            tracing::warn!("fips loop task exited on its own; rebuilding the node");
            self.loop_task = None;
            self.shutdown_tx = None;
            self.node_running = false;
            self.node_live.store(false, Ordering::Relaxed);
        }
        if self.node_running {
            return;
        }
        // Never build a second node while the previous one's transports are
        // still up. They would both drive the one shared Kotlin BLE radio, and
        // the node the UI reads (the new one, which rebinds the control socket
        // last) is not the node doing the work — so the app reports an empty
        // room while BLE is genuinely peered. Queue the start instead;
        // `poll_pending_start` replays it on the next state read, within a
        // second of the drain finishing.
        if self.stopping.load(Ordering::Acquire) {
            self.start_pending = true;
            self.node_status = "waiting for the previous node to stop".to_string();
            return;
        }
        self.start_pending = false;
        self.forget_nearby();
        // Rebuild the node if a prior stop consumed it (BLE toggled off then on).
        // A capability report that arrived since the last build is picked up
        // here — this is the "next node start" the Aware pool is resized at.
        if self.node.is_none() {
            let aware_slots = Self::configured_aware_slots(&self.data_dir);
            match Self::build_node(&self.data_dir, self.wifi_aware_enabled, aware_slots) {
                Ok(n) => {
                    self.node = Some(n);
                    self.aware_slots = aware_slots;
                }
                Err(e) => {
                    self.error = format!("rebuild node: {e}");
                    return;
                }
            }
        }
        // `mut` is used only on Android (enable_app_owned_tun); allow on the host.
        #[allow(unused_mut)]
        let mut node = self.node.take().expect("node present after rebuild");
        let rt = match self.rt.as_ref() {
            Some(rt) => rt,
            None => {
                self.error = "no runtime".to_string();
                return;
            }
        };
        // Enable the app-owned TUN before the node moves into the loop task: the
        // Android VpnService owns the fd, so FIPS exchanges IPv6 packet bytes over
        // channels (and skips system-TUN creation). The JNI packet bridge pumps
        // these channels. Android-only (the host has no VpnService).
        #[cfg(target_os = "android")]
        {
            // MSS ceiling from FIPS's effective IPv6 MTU (transport_mtu-77) minus
            // the IPv6+TCP headers — same as the system-TUN path's max_mss.
            let max_mss = node.effective_ipv6_mtu().saturating_sub(60);
            let (tun_outbound_tx, tun_inbound_rx) = node.enable_app_owned_tun();
            crate::tun_bridge::install(tun_outbound_tx, tun_inbound_rx, max_mss);
            // Let Android learn each UDP transport's raw fd once it opens, so
            // every lane can pin its own socket to its own local-only network
            // (the Wi-Fi Aware NDP, the `!FIPS` AP) — otherwise handshake
            // replies are lost to a competing validated default network (e.g.
            // cellular), and worse, a socket pinned to one lane's network
            // cannot reach the other lane's peers at all. Deliveries are
            // labelled with the instance name, so a radio can only ever be
            // handed its own descriptor.
            crate::udp_fd_bridge::install(node.enable_app_owned_udp_fd());
            // Hand this node's BLE radio slot to the JNI bridge. The radio
            // itself belongs to `BleService` and may already be running (it
            // deliberately does not bounce the node when it starts a fresh
            // one), so the bridge installs whatever it is holding into the new
            // slot rather than waiting to be handed a radio.
            crate::ble_bridge_jni::set_radio_slot(node.enable_app_owned_ble_radio());
            // USB accessories opened before this node existed are handed to
            // it now, and later ones go straight to it.
            crate::usb_bridge::install(node.enable_app_owned_usb());
        }
        // The rx loop serves until this fires, then drains in place. Dropping
        // the sender resolves the receiver too, so a runtime torn down without a
        // `StopNode` still asks the node to shut down rather than vanishing.
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let task = rt.spawn(async move {
            let mut node = node;
            if let Err(e) = node.start().await {
                tracing::error!("fips node start failed: {e}");
                // A partial start can still have left children up (a transport
                // bound, the responder listening). Tear down what exists rather
                // than dropping the node on top of them.
                #[cfg(target_os = "android")]
                crate::udp_fd_bridge::withdraw_all();
                node.finish_shutdown().await;
                return;
            }
            // Publish where the built-in `.fips` responder bound, so the TUN
            // pump can forward queries to it. This has to happen *here*, inside
            // the task: `dns_local_addr()` is only meaningful after `start()`
            // returns, and `run_rx_loop` below borrows the node for the rest of
            // its life, so this is the only moment a `&Node` exists and the
            // value is settled. `None` means the responder never came up (its
            // bind only warns), and `.fips` then resolves to nothing rather
            // than to an address the node has no key for.
            let dns_addr = node.dns_local_addr();
            match dns_addr {
                Some(addr) => tracing::info!(%addr, "fips DNS responder listening"),
                None => tracing::warn!("fips DNS responder is not running; .fips will not resolve"),
            }
            crate::dns_intercept::set_responder_addr(dns_addr);
            // Serves until `StopNode` fires the signal (or the packet channel
            // closes), then runs fips's bounded in-place drain and returns.
            if let Err(e) = node
                .run_rx_loop_with_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
            {
                tracing::warn!("fips rx loop ended: {e}");
            }
            // The half that actually stops the radios. The BLE accept loop, the
            // scan+probe loop and the advertiser are separately spawned tasks
            // holding `Arc` clones of the pool, the io and the stats; only
            // `Transport::stop` — reached from here — aborts them, and `Drop`
            // cannot run async teardown to catch them.
            //
            // Withdraw the UDP descriptors first, so the radios stop pinning
            // a number that is about to be closed and may then be reused.
            // Android-only like the `install` it undoes: on the host the lane
            // registry belongs to the bridge's own tests, which this would race.
            #[cfg(target_os = "android")]
            crate::udp_fd_bridge::withdraw_all();
            node.finish_shutdown().await;
            // The responder socket is gone with the node's children, so retract
            // its address now (not at `StopNode`: it kept answering for the
            // whole drain window). Nothing can have republished it in between —
            // `start_node` will not build a new node until this task has
            // finished.
            crate::dns_intercept::set_responder_addr(None);
            tracing::info!("fips node stopped and its transports torn down");
        });
        // The control socket is bound inside `run_rx_loop`, so peer queries only
        // start making sense once this flag is up — and even then not for the
        // first tick or two.
        self.node_live.store(true, Ordering::Relaxed);
        self.loop_task = Some(task);
        self.shutdown_tx = Some(shutdown_tx);
        self.node_running = true;
        self.node_status = "running".to_string();
    }

    /// Stop the node — without blocking, and without leaving its transports
    /// running.
    ///
    /// This used to be `loop_task.abort()`, on the belief that dropping the node
    /// stopped its transports. It does not. The BLE accept loop, the scan+probe
    /// loop and the advertiser are *separately spawned* tokio tasks holding
    /// `Arc` clones of the connection pool, the io backend and the stats;
    /// aborting the parent touches none of them, and async teardown cannot run
    /// from `Drop`. The old node kept scanning, advertising and dialling the one
    /// shared Kotlin radio forever, and the next `StartNode` stacked a second
    /// node on top of it — two DNS responders, two BLE transports, one process.
    /// The new node rebound the control socket last, so `show_peers` reported
    /// *its* peers (none) while the old node held the live BLE session.
    ///
    /// The constraint that makes this awkward: `stop_node` runs on the FFI
    /// thread under the reducer mutex, so it must never await the teardown.
    /// Instead it fires the shutdown signal and hands the waiting to a detached
    /// watchdog. `start_node` refuses to build a new node until that watchdog
    /// clears [`Self::stopping`], and `poll_pending_start` replays the queued
    /// start when it does.
    fn stop_node(&mut self) {
        // An explicit stop cancels a start that was queued behind an earlier one.
        self.start_pending = false;
        self.forget_nearby();
        // Ask the rx loop to drain. Dropping the sender would do it too; sending
        // says so explicitly, and a closed receiver just means the task is
        // already on its way out.
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let task = self.loop_task.take();
        if let (Some(task), Some(rt)) = (task, self.rt.as_ref()) {
            self.stopping.store(true, Ordering::Release);
            let stopping = self.stopping.clone();
            rt.spawn(async move {
                let mut task = task;
                if tokio::time::timeout(NODE_STOP_TIMEOUT, &mut task)
                    .await
                    .is_err()
                {
                    tracing::error!(
                        timeout_secs = NODE_STOP_TIMEOUT.as_secs(),
                        "fips node teardown did not finish; aborting the loop task as a last \
                         resort — its BLE loops may survive and fight the next node for the radio"
                    );
                    task.abort();
                    let _ = task.await;
                    // The task never reached its own retraction.
                    #[cfg(target_os = "android")]
                    crate::udp_fd_bridge::withdraw_all();
                    crate::dns_intercept::set_responder_addr(None);
                }
                // Releases the gate in `start_node`: the transports are down (or
                // as down as an abort can make them), so a new node may claim
                // the radio. Ordered after the retraction above so a queued
                // start can only ever publish a fresh responder address.
                stopping.store(false, Ordering::Release);
            });
        } else {
            // Nothing was running (or there is no runtime): no drain to wait
            // for, so retract the responder address here instead.
            crate::dns_intercept::set_responder_addr(None);
            self.stopping.store(false, Ordering::Release);
        }
        // Gates the 8s peer tick and the platform-peer drainer off immediately:
        // the node is on its way out and must not be handed new peers to dial.
        // The control socket does keep answering for the drain window, but
        // nothing should be reading a draining node's peer list.
        self.node_live.store(false, Ordering::Relaxed);
        self.peer_cache.lock().unwrap().clear();
        *self.peer_feed.lock().unwrap() = PeerFeedHealth::default();
        self.node_running = false;
        self.node_status = "stopped".to_string();
    }

    /// Replay a `StartNode` that arrived while the previous node was still
    /// draining. Called from `state_json` — which the UI polls at 1Hz and which
    /// every `dispatch_json` ends with — so a queued start lands within about a
    /// second of the old node actually being down.
    fn poll_pending_start(&mut self) {
        if self.start_pending && !self.stopping.load(Ordering::Acquire) {
            tracing::info!("previous node is down; starting the queued node");
            self.start_node();
        }
    }

    /// Parse a JSON action, reduce it, and return the new state as JSON. A bad
    /// action string never crashes the runtime — it is captured into `error`.
    pub fn dispatch_json(&mut self, action_json: &str) -> String {
        match serde_json::from_str::<NativeAppAction>(action_json) {
            Ok(action) => self.dispatch(action),
            Err(e) => {
                self.error = format!("invalid action JSON: {e}");
                self.rev += 1;
            }
        }
        self.state_json()
    }

    pub fn state(&self) -> AppState {
        // Peers as of the last 8s tick. `state()` holds the reducer mutex on the
        // FFI thread, so it must never query the control socket itself — a
        // connect + write + read with a 5s timeout is not a drop-in for the
        // lock-free snapshot read this replaces.
        let peer_views: Vec<PeerView> = self.peer_cache.lock().unwrap().clone();

        let ble_peers: Vec<BlePeer> = peer_views
            .iter()
            .map(|p| BlePeer {
                node_addr_hex: p.node_addr_hex.clone(),
                npub: p.npub.clone(),
                connected: p.connected,
                psm: 0, // not surfaced in the snapshot yet
                rssi: None,
            })
            .collect();
        let ble_adverts = self.ble_adverts();

        // The names linked peers gave in their invitations, by device npub.
        let link_names: std::collections::HashMap<String, String> = self
            .link_service
            .as_ref()
            .map(|svc| svc.links.peer_names())
            .unwrap_or_default();

        // Lane-origin overrides (npub → observed lane, e.g. "aware" vs the
        // fips-reported "udp"): both Wi-Fi Aware and the LAN/AP lane ride
        // fips's plain UDP transport and share one JNI push site today
        // (`aware_bridge_jni.rs`'s hardcoded `TRANSPORT_TYPE = "udp"`), so
        // fips cannot tell them apart — only the Kotlin push site can. Read
        // from `lane_observation`'s process-global record of the lane each
        // npub was last pushed on (Android; empty on the host build).
        let lane_by_npub = self.observed_lane_by_npub();

        // Per-peer attempt history (role / discovery latency / outcome / send
        // failures) plus the learned address-to-node-address pairs the merge
        // uses to collapse an advert into its peer row.
        //
        // The live fips log is folded into the persistent store and read back
        // merged, so a freshly launched app shows what was recorded before the
        // last force-stop alongside the newest live attempts. `observe` does no
        // I/O — it runs here on the FFI thread — and the flush is spawned onto
        // the tokio runtime, rate limited to once every few seconds.
        let ble_attempts = match self.attempt_store.as_ref() {
            Some(store) => {
                store.observe(&self.ble_attempts());
                if store.flush_due() {
                    if let Some(rt) = self.rt.as_ref() {
                        let store = Arc::clone(store);
                        let at = now_ms();
                        rt.spawn(async move { store.flush(at) });
                    }
                }
                store.snapshot()
            }
            None => self.ble_attempts(),
        };

        let peers = crate::peer_diagnostics::merge_peers(
            &peer_views,
            &ble_peers,
            &ble_adverts,
            &link_names,
            &lane_by_npub,
            &crate::advert_names::snapshot(),
            &ble_attempts,
            now_ms(),
        );

        AppState {
            rev: self.rev,
            error: self.error_with_feed_health(),
            app_version: self.app_version.clone(),
            multipath_core: cfg!(feature = "fips-multipath"),
            napplet_review: self.napplet_review.lock().unwrap().clone(),
            napplet_status: self
                .content
                .as_ref()
                .map(|c| c.napplet_status_snapshot())
                .unwrap_or_default(),
            napplet_domains: myco_napplet_runtime::IMPLEMENTED_DOMAINS
                .iter()
                .filter(|d| !myco_napplet_runtime::MANDATORY_DOMAINS.contains(d))
                .map(|d| d.to_string())
                .collect(),
            account: self.account.as_ref().map(|a| a.view()).unwrap_or_default(),
            intent_handlers: self.intent_views(),
            identity: self.identity.clone(),
            node: NodeStatus {
                running: self.node_running,
                // The drain is a real, visible state: the node is neither
                // running nor yet gone, and a queued start is waiting on it.
                // Saying so beats a flat "stopped" that the toggle contradicts.
                status_text: if self.stopping.load(Ordering::Acquire) {
                    if self.start_pending {
                        "restarting (draining the previous node)".to_string()
                    } else {
                        "stopping (draining)".to_string()
                    }
                } else {
                    self.node_status.clone()
                },
            },
            ble: {
                let (scanning, scanning_known, advertising, advertising_known) =
                    self.ble_radio_state();
                BleStatus {
                    enabled: self.ble_enabled,
                    role: "peripheral+central".to_string(),
                    scanning,
                    scanning_known,
                    advertising,
                    advertising_known,
                    adapter_name: if self.node_running {
                        "ble0".to_string()
                    } else {
                        "—".to_string()
                    },
                }
            },
            ble_peers,
            ble_adverts,
            wifi_aware: {
                let (scanning, scanning_known) = self.aware_radio_state();
                WifiAwareStatus {
                    enabled: self.wifi_aware_enabled,
                    port: if self.wifi_aware_enabled {
                        AWARE_UDP_BASE_PORT
                    } else {
                        0
                    },
                    slots: self.aware_slots,
                    scanning,
                    scanning_known,
                }
            },
            sites: self
                .content
                .as_ref()
                .map(|c| c.sites_snapshot())
                .unwrap_or_default(),
            library: self
                .content
                .as_ref()
                .map(|c| c.library_snapshot())
                .unwrap_or_default(),
            cache: self
                .content
                .as_ref()
                .map(|c| c.cache_view())
                .unwrap_or_else(CacheView::empty),
            offline_only: self
                .content
                .as_ref()
                .map(|c| c.is_offline_only())
                .unwrap_or(false),
            public_nodes: match (self.public_nodes.as_ref(), self.content.as_ref()) {
                (Some(public_nodes), Some(content)) => public_nodes.view(
                    &peer_views,
                    crate::public_nodes::Gate {
                        offline_only: content.is_offline_only(),
                        internet_down: content.internet_looks_down(),
                        node_live: self.node_live.load(Ordering::Relaxed),
                    },
                    now_ms(),
                ),
                _ => Default::default(),
            },
            relay_backend: self
                .content
                .as_ref()
                .map(|c| c.relay_health())
                .unwrap_or_default(),
            pending_relay_url: self.pending_relay_url.clone(),
            blob_backend: self
                .content
                .as_ref()
                .map(|c| c.blobs_health())
                .unwrap_or_default(),
            pending_blossom_url: self.pending_blossom_url.clone(),
            update_check: self
                .content
                .as_ref()
                .map(|c| c.update_check_snapshot())
                .unwrap_or_default(),
            neighborhoods: self.neighborhoods_view(),
            peers,
        }
    }

    /// `self.error` plus, once the peer feed has failed
    /// [`PEER_FEED_FAILURES_BEFORE_ERROR`] ticks running, a line saying so.
    ///
    /// The tick is a detached task with no `&mut self`, so it cannot write
    /// `self.error` itself; it records into a shared health slot and the banner
    /// is composed here. Without this the only symptom of an unbound control
    /// socket is an empty peer list, which is exactly what a room with no peers
    /// in it looks like.
    fn error_with_feed_health(&self) -> String {
        let health = self.peer_feed.lock().unwrap();
        if health.consecutive_failures < PEER_FEED_FAILURES_BEFORE_ERROR {
            return self.error.clone();
        }
        let note = format!(
            "peer state unavailable ({} failed queries): {}",
            health.consecutive_failures, health.last_error
        );
        if self.error.is_empty() {
            note
        } else {
            format!("{}; {note}", self.error)
        }
    }

    /// The BLE radio's observed scanning/advertising state, as
    /// `(scanning, scanning_known, advertising, advertising_known)`, read from
    /// the BLE bridge's process-global flags rather than derived from other
    /// flags. Each `known` is false until Kotlin has pushed at least once (or
    /// on the host build, where the BLE bridge does not exist) — the UI renders
    /// unknown rather than guessing false.
    ///
    /// Diagnostic only: it decides whether the Dev tab's radio self-check card
    /// renders "active"/"idle" or "unknown", nothing more.
    #[cfg(target_os = "android")]
    fn ble_radio_state(&self) -> (bool, bool, bool, bool) {
        let (scanning, scanning_known) = match crate::ble_bridge_jni::ble_scanning() {
            Some(v) => (v, true),
            None => (false, false),
        };
        let (advertising, advertising_known) = match crate::ble_bridge_jni::ble_advertising() {
            Some(v) => (v, true),
            None => (false, false),
        };
        (scanning, scanning_known, advertising, advertising_known)
    }

    #[cfg(not(target_os = "android"))]
    fn ble_radio_state(&self) -> (bool, bool, bool, bool) {
        (false, false, false, false)
    }

    /// The Wi-Fi Aware lane's observed discovering state, read from the Aware
    /// bridge's process-global flag rather than derived from other flags.
    /// `known` is false until Kotlin has pushed at least once (or on the host
    /// build, where the Aware bridge does not exist).
    #[cfg(target_os = "android")]
    fn aware_radio_state(&self) -> (bool, bool) {
        match crate::aware_bridge_jni::aware_discovering() {
            Some(v) => (v, true),
            None => (false, false),
        }
    }

    #[cfg(not(target_os = "android"))]
    fn aware_radio_state(&self) -> (bool, bool) {
        (false, false)
    }

    /// The lane ("aware" vs. "udp") each currently known npub was last
    /// observed reached over, read from `lane_observation`'s process-global
    /// record — the only place that can distinguish Wi-Fi Aware from the
    /// LAN/AP lane, both of which ride fips's plain UDP transport. Empty on
    /// the host build, where the Android Aware JNI bridge never pushes.
    #[cfg(target_os = "android")]
    fn observed_lane_by_npub(&self) -> std::collections::HashMap<String, String> {
        crate::lane_observation::snapshot()
    }

    #[cfg(not(target_os = "android"))]
    fn observed_lane_by_npub(&self) -> std::collections::HashMap<String, String> {
        std::collections::HashMap::new()
    }

    /// Raw scan adverts (address / PSM / RSSI) seen by the BLE radio.
    ///
    /// TODO(stage 2): always empty. `AndroidBleBridge::advert_views()` is gone;
    /// the bridge forwards each advert straight into the transport's scanner
    /// channel now and keeps no list. Every advert still crosses
    /// `bleDeliverScan` in `ble_bridge_jni`, so the cheapest restoration is a
    /// small Myco-owned ring populated there. Diagnostic only: this feeds
    /// `AppState.ble_adverts` and the merge step that collapses an advert onto
    /// an existing peer row.
    fn ble_adverts(&self) -> Vec<BleAdvert> {
        Vec::new()
    }

    /// Per-peer BLE connect-attempt history.
    ///
    /// TODO(stage 2): always empty, so every Dev-tab row renders as having no
    /// recorded history. `fips::transport::ble::attempts` is gone; the restacked
    /// transport counts connect outcomes into `BleStats`, readable over the
    /// control socket's `show_transports`. Note the shape gap before wiring it:
    /// those are aggregate counters per transport, and these are per-attempt
    /// records keyed by BLE address. Diagnostic only — verified by tracing every
    /// consumer (`AttemptStore`, `merge_peers`, `AppState.peers`, the Kotlin Dev
    /// tab); nothing branches on it.
    fn ble_attempts(&self) -> Vec<crate::ble_diag::BlePeerAttempts> {
        Vec::new()
    }

    pub fn state_json(&mut self) -> String {
        // The 1Hz UI poll is also the clock a deferred start runs on; see
        // `poll_pending_start`.
        self.poll_pending_start();
        serde_json::to_string(&self.state())
            .unwrap_or_else(|e| format!(r#"{{"error":"serialize failed: {e}"}}"#))
    }
}

/// A napplet Myco installs on first run.
pub(crate) struct DefaultNapplet {
    /// What the Library calls it until the manifest says otherwise.
    pub title: &'static str,
    /// Its `naddr`: the author and `d` tag it is pinned to, with relay hints.
    pub pointer: &'static str,
    /// The permissions Myco vetted it for. Seeding records them as reviewed,
    /// so a served version declaring no more than these opens with what it
    /// declares granted and no review sheet — at first open and after an
    /// update from the same author. A version declaring anything else still
    /// goes through the sheet, and what the user switched off stays off.
    ///
    /// Kept to what the app does today (its published `requires`; see
    /// `DEFAULT_GRANTS` for what every napplet gets anyway). Widening one here reaches every install still on
    /// the seeded entry at its next open, so it is a review in itself.
    pub expected: &'static [&'static str],
    /// Only a fresh install gets it. An install that has seeded before (its
    /// marker exists) records it as seeded without installing it, so it never
    /// appears there unasked. `false` reaches existing installs once, at their
    /// next launch.
    pub new_installs_only: bool,
}

/// Napplets installed by default. Pinned with only the default grants and
/// their expected permissions as the reviewed list. Each is seeded once per
/// install; one added here later still reaches devices that were seeded
/// before it, unless it is [`DefaultNapplet::new_installs_only`].
pub(crate) const DEFAULT_NAPPLETS: &[DefaultNapplet] = &[
    // Its published manifest declares no `requires`.
    DefaultNapplet {
        title: "DingDong",
        pointer: "naddr1qvzqqqyf8ypzpwa4mkswz4t8j70s2s6q00wzqv7k7zamxrmj2y4fs88aktcfuf68qyt8wumn8ghj7un9d3shjtnswf5k6ctv9ehx2aqpp4mhxue69uhkummn9ekx7mqpz4mhxue69uhhyetvv9ujuerfw36x7tnsw43qqzryd9hxwer0denstp6v0k",
        expected: &[],
        new_installs_only: false,
    },
    // d=discover. Its published manifest declares `outbox` and `theme`.
    DefaultNapplet {
        title: "AppStore",
        pointer: "naddr1qvzqqqyf8ypzpwa4mkswz4t8j70s2s6q00wzqv7k7zamxrmj2y4fs88aktcfuf68qyt8wumn8ghj7un9d3shjtnswf5k6ctv9ehx2aqpp4mhxue69uhkummn9ekx7mqpz4mhxue69uhhyetvv9ujuerfw36x7tnsw43qqzryd9ekxmmkv4eqc3hahf",
        expected: &["outbox", "theme"],
        new_installs_only: false,
    },
    // d=chronofeed: follows' notes and reposts, newest first. Its published
    // manifest declares these; `local` and `link` are default grants.
    DefaultNapplet {
        title: "Chronofeed",
        pointer: "naddr1qq9xx6rjdahx7en9v4jqz9nhwden5te0wfjkccte9ec8y6tdv9kzumn9wsqs6amnwvaz7tmwdaejumr0dsq32amnwvaz7tmjv4kxz7fwv35hgar09ec82cszyzamthdqu92k09ulq4p5q77uyqeadu9mkv8hy5f2nqw0mvhsncn5wqcyqqqgjwghpt0eg",
        expected: &["identity", "outbox", "relay", "resource", "theme"],
        new_installs_only: true,
    },
    // d=simpleprofile: the `profile` role (NAP-INTENT), so tapping a person
    // in Chronofeed opens it. Its published manifest declares these.
    DefaultNapplet {
        title: "Simple Profile",
        pointer: "naddr1qvzqqqyf8ypzpwa4mkswz4t8j70s2s6q00wzqv7k7zamxrmj2y4fs88aktcfuf68qyt8wumn8ghj7un9d3shjtnswf5k6ctv9ehx2aqpp4mhxue69uhkummn9ekx7mqpz4mhxue69uhhyetvv9ujuerfw36x7tnsw43qqrtnd9khqmr9wpex7enfd3jsgxyu7t",
        expected: &["identity", "inc", "outbox", "relay", "resource", "theme"],
        new_installs_only: true,
    },
    // d=noris: a long-form reader after Boris — NIP-23 articles, NIP-84
    // highlights. The `article` and `highlight` roles (NAP-INTENT), so an
    // article or a highlight in Chronofeed opens it. Its published manifest
    // declares these.
    DefaultNapplet {
        title: "Noris",
        pointer: "naddr1qvzqqqyf8ypzpwa4mkswz4t8j70s2s6q00wzqv7k7zamxrmj2y4fs88aktcfuf68qyt8wumn8ghj7un9d3shjtnswf5k6ctv9ehx2aqpp4mhxue69uhkummn9ekx7mqpz4mhxue69uhhyetvv9ujuerfw36x7tnsw43qqptwdaexjuc6vq773",
        expected: &["identity", "inc", "outbox", "relay", "resource", "theme"],
        new_installs_only: true,
    },
    // d=composer: write a note, a reply or a quote. The `composer` role
    // (NAP-INTENT, `napplet:composer/open`), so Reply and Quote elsewhere
    // open it. Its published manifest declares these.
    DefaultNapplet {
        title: "Composer",
        pointer: "naddr1qvzqqqyf8ypzpwa4mkswz4t8j70s2s6q00wzqv7k7zamxrmj2y4fs88aktcfuf68qyt8wumn8ghj7un9d3shjtnswf5k6ctv9ehx2aqpp4mhxue69uhkummn9ekx7mqpz4mhxue69uhhyetvv9ujuerfw36x7tnsw43qqzrrdakhqmmnv4eq8x2lsv",
        expected: &["identity", "inc", "outbox", "relay", "resource", "theme"],
        new_installs_only: true,
    },
    // d=doodleduo: a two-player drawing game over NAP-WEBRTC. Its published
    // manifest declares these.
    DefaultNapplet {
        title: "Doodle Duo",
        pointer: "naddr1qqykgmm0v3kx2er4duq32amnwvaz7tmjv4kxz7fwv35hgar09ec82cspzemhxue69uhhyetvv9ujuurjd9kkzmpwdejhgq3qhw6amg8p24ne08c9gdq8hhpqx0t0pwanpae9z25crn7m9uy7yarsxpqqqzynjpn23gf",
        expected: &[
            "identity", "intent", "neighbor", "outbox", "relay", "theme", "upload", "webrtc",
        ],
        new_installs_only: true,
    },
    // d=minesweeper, by another author, whose manifest lives on
    // relay.ditto.pub. Its published manifest declares these.
    DefaultNapplet {
        title: "Minesweeper",
        pointer: "naddr1qq9k66twv4ehwet9wpjhyqg4waehxw309aex2mrp0yhxg6t5w3hjuur4vgq3vamnwvaz7tmjv4kxz7fwwpexjmtpdshxuet5qgszv6q4uryjzr06xfxxew34wwc5hmjfmfpqn229d72gfegsdn2q3fgrqsqqpzfemcfdd8",
        expected: &["common", "config", "identity", "outbox"],
        new_installs_only: true,
    },
    // d=bitchat: mesh chat, in place of the myco-bitchat nsite that used to
    // be seeded. New installs only: an existing install already has that
    // nsite. Its published manifest declares these.
    DefaultNapplet {
        title: "bitchat",
        pointer: "naddr1qqrky6t5vd5xzaqpz4mhxue69uhhyetvv9ujuerfw36x7tnsw43qz9nhwden5te0wfjkccte9ec8y6tdv9kzumn9wspzpwa4mkswz4t8j70s2s6q00wzqv7k7zamxrmj2y4fs88aktcfuf68qvzqqqyf8yh9jgdp",
        expected: &["identity", "neighbor", "outbox", "relay", "storage", "theme"],
        new_installs_only: true,
    },
];

/// The expected permissions of the default napplet at `(author_npub, d_tag)`,
/// or `None` when no default lives at that address. Matched on the author as
/// well as the `d` tag: someone else's napplet under the same name is not the
/// one Myco vetted.
pub(crate) fn default_napplet_expected(
    author_npub: &str,
    d_tag: Option<&str>,
) -> Option<Vec<String>> {
    use nostr::nips::nip19::ToBech32;
    DEFAULT_NAPPLETS.iter().find_map(|default| {
        let addr = crate::napplet::NappletAddr::parse(default.pointer).ok()?;
        let npub = addr.author.to_bech32().ok()?;
        (npub == author_npub && addr.d_tag.as_deref() == d_tag)
            .then(|| default.expected.iter().map(|d| d.to_string()).collect())
    })
}

/// What a `seeded-napplets` marker written before per-napplet tracking means:
/// every default that existed then (DingDong alone) was seeded.
const LEGACY_SEEDED_NAPPLETS: &[&str] =
    &["npub1hw6amg8p24ne08c9gdq8hhpqx0t0pwanpae9z25crn7m9uy7yarse465gr:dingdong"];

/// The defaults already seeded on this install, as `<npub>:<d>` keys, one per
/// line of the marker. A legacy `1` marker stands for [`LEGACY_SEEDED_NAPPLETS`].
/// `None` when the marker exists but cannot be read: seeding then waits for a
/// launch that can read it, rather than re-seeding what the user removed.
fn seeded_napplet_keys(marker: &Path) -> Option<std::collections::BTreeSet<String>> {
    let text = match std::fs::read_to_string(marker) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Default::default()),
        Err(e) => {
            tracing::warn!(error = %e, "default-napplet-seed marker unreadable; not seeding");
            return None;
        }
    };
    if text.trim() == "1" {
        return Some(
            LEGACY_SEEDED_NAPPLETS
                .iter()
                .map(|k| k.to_string())
                .collect(),
        );
    }
    Some(
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// Pin the default napplets and start a fetch of each, once per napplet per
/// install.
///
/// Its own marker, not the old nsite seed's `seeded-defaults`, which a
/// device upgraded from a build without napplets already carries. The marker
/// lists each default seeded so far, so one
/// added in a later release is seeded on upgrade while one the user removed is
/// never re-seeded. The seed does not stand up a
/// [`crate::napplet::NappletHost`] (that would generate the user key, which
/// D3 reserves for first napplet use); it fetches over the bare seams.
fn seed_default_napplets(content: &Arc<Content>, rt: &Runtime, data_dir: &Path) {
    use nostr::nips::nip19::ToBech32;

    let marker = data_dir.join("seeded-napplets");
    // No marker yet: nothing has ever been seeded here, so this is a fresh
    // install and gets every default.
    let fresh = !marker.exists();
    let Some(mut seeded) = seeded_napplet_keys(&marker) else {
        return;
    };
    for default in DEFAULT_NAPPLETS {
        let (title, pointer) = (&default.title, &default.pointer);
        let expected: Vec<String> = default.expected.iter().map(|d| d.to_string()).collect();
        let addr = match crate::napplet::NappletAddr::parse(pointer) {
            Ok(addr) => addr,
            Err(e) => {
                tracing::warn!(pointer, error = %e, "default napplet pointer did not parse; skipping seed");
                continue;
            }
        };
        let npub = addr.author.to_bech32().unwrap_or_default();
        // Recorded before the installed check below: a default the user already
        // installed by hand counts as seeded, so removing it later is final.
        let key = format!("{npub}:{}", addr.d_tag.as_deref().unwrap_or(""));
        if !seeded.insert(key) {
            adopt_legacy_seeded_napplet(content, &npub, addr.d_tag.as_deref(), &expected);
            continue;
        }
        if default.new_installs_only && !fresh {
            // Recorded above, so it is never installed here later either.
            tracing::info!(
                title,
                "default napplet is for new installs only; not seeded"
            );
            continue;
        }
        let shell_host =
            myco_napplet_runtime::host::shell_host(&addr.author.to_bytes(), addr.d_tag.as_deref());

        // `add_napplet_to_library` replaces the grants and the reviewed list,
        // and a review the user already gave must not be rewritten by a seed.
        if content
            .napplet_grants(&npub, addr.d_tag.as_deref())
            .is_some()
        {
            tracing::info!(title, "default napplet already installed; not re-seeding");
            continue;
        }

        // The defaults every napplet gets, granted; the expected permissions
        // Myco vetted it for, reviewed. `open_with` grants what a served
        // version declares within that list — at the first tap, and after an
        // update — with no sheet, and reports anything beyond it as
        // `unreviewed` for the review sheet over the app's window.
        content.add_napplet_to_library(
            &npub,
            addr.d_tag.as_deref(),
            Some(title),
            &shell_host,
            crate::napplet::effective_grants(&[]),
            expected.clone(),
            pointer,
            crate::content::now_secs(),
        );
        content.mark_napplet_preinstalled(&npub, addr.d_tag.as_deref(), &expected);

        // At first run no neighborhood is linked yet and the internet may be
        // missing: one still not here is fetched again while it is missing
        // ([`retry_missing_defaults`]), from phones in reach as well.
        let content = content.clone();
        let addr = addr.clone();
        rt.spawn(async move {
            match fetch_default_napplet(content, addr).await {
                Ok(()) => tracing::info!(title, "default napplet fetched"),
                Err(e) => tracing::info!(
                    title,
                    error = %e,
                    "default napplet not fetched yet; looked for again while missing"
                ),
            }
        });
    }
    // Rewritten only when it changes: a new default seeded, or a legacy `1`
    // marker converted to the list form.
    let text: String = seeded.iter().map(|k| format!("{k}\n")).collect();
    if std::fs::read_to_string(&marker).ok().as_deref() == Some(text.as_str()) {
        return;
    }
    // Temp file + rename: a crash mid-write must not leave a truncated
    // marker, which would read as "nothing seeded" and bring removed apps back.
    let tmp = marker.with_extension("tmp");
    if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &marker)) {
        tracing::warn!(error = %e, "could not write default-napplet-seed marker");
    }
}

/// Fetch preinstalled napplet `addr` onto this phone from where
/// [`napplet_sources`] looks (the neighborhoods, then the internet unless
/// offline-only), then bring the tiles up to date. The first-run seed and
/// [`retry_missing_defaults`] both fetch through here.
async fn fetch_default_napplet(
    content: Arc<crate::content::Content>,
    addr: crate::napplet::NappletAddr,
) -> anyhow::Result<()> {
    let sources = napplet_sources(
        &addr,
        content.extension_source(crate::neighbor::extensions::NAPPLET_UPDATES),
        content.relay(),
        content.is_offline_only(),
    );
    let (relay, blobs) = (content.relay(), content.blobs());
    let mut fetched = Err(anyhow::anyhow!("no neighborhood or relay to ask"));
    for source in &sources {
        fetched = crate::napplet::ingest_into(
            relay.as_ref(),
            blobs.as_ref(),
            &*content,
            &addr,
            source.as_ref(),
        )
        .await
        .map(|_| ());
        if fetched.is_ok() {
            break;
        }
    }
    // Whichever way it went, the tile state is right.
    content.refresh_napplet_status().await;
    fetched
}

/// Fetch again each preinstalled napplet that is still not on this phone,
/// one attempt at a time per napplet (`fetching`). Run every
/// [`LIBRARY_RETRY_EVERY`]: a phone in reach that holds it, or the internet
/// coming back, finishes it with no tap on the dimmed tile.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn retry_missing_defaults(
    content: &Arc<crate::content::Content>,
    fetching: &Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
) {
    for pointer in content.missing_preinstalled_napplets() {
        let Ok(addr) = crate::napplet::NappletAddr::parse(&pointer) else {
            continue;
        };
        if !fetching.lock().unwrap().insert(pointer.clone()) {
            continue;
        }
        let (content, fetching) = (content.clone(), fetching.clone());
        tokio::spawn(async move {
            match fetch_default_napplet(content, addr).await {
                Ok(()) => tracing::info!(pointer, "missing default napplet fetched"),
                Err(e) => tracing::debug!(pointer, error = %e, "default napplet still missing"),
            }
            fetching.lock().unwrap().remove(&pointer);
        });
    }
}

/// Bring a default napplet seeded before preinstalled entries were marked up
/// to the current shape: flagged as preinstalled, its expected permissions
/// counted as reviewed.
///
/// Those seeds wrote the defaults as granted and an empty reviewed list, so
/// that each declared domain was asked about at first open — and an update
/// to AppStore that declared `outbox` queued a review nobody was looking at
/// and withheld the capability meanwhile. Only that exact shape is adopted:
/// an entry whose reviewed list is not empty went through the review sheet
/// and is the user's own answer, and one already flagged needs nothing. A
/// user who installed a default by hand before it was seeded left a reviewed
/// list behind unless it declared nothing at all — and then the expected set
/// adds nothing its defaults did not already give (DingDong's `mesh`).
fn adopt_legacy_seeded_napplet(
    content: &Content,
    npub: &str,
    d_tag: Option<&str>,
    expected: &[String],
) {
    let Some(grants) = content.napplet_grants(npub, d_tag) else {
        return;
    };
    if !grants.reviewed.is_empty() || content.napplet_is_preinstalled(npub, d_tag) {
        return;
    }
    tracing::info!(
        napplet = %d_tag.unwrap_or("<root>"),
        ?expected,
        "a default napplet seeded before its expected permissions were recorded; adopting"
    );
    content.mark_napplet_preinstalled(npub, d_tag, expected);
}

/// Milliseconds since the Unix epoch, passed to `merge_peers` (reserved for
/// future staleness-based state work; unused by today's merge logic).
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `AppRuntime` is shared across JVM threads behind a `Mutex` (see `jni_abi`),
/// so it must be `Send`. Assert it at compile time on every target — including
/// the host — so a non-`Send` field is caught here, not only in the Android build.
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<AppRuntime>();
};

/// Update reviews waiting on the window that opened them, keyed by
/// [`napplet_update_key`]. See `AppRuntime::napplet_updates`.
pub(crate) type NappletUpdates =
    Arc<std::sync::Mutex<std::collections::HashMap<String, crate::napplet::NappletReview>>>;

/// How [`NappletUpdates`] names a napplet: `<npub>:<d>`, the Library's key.
fn napplet_update_key(npub: &str, d_tag: Option<&str>) -> String {
    format!("{npub}:{}", d_tag.unwrap_or(""))
}

/// A napplet open, prepared under the runtime lock and run without it.
///
/// The resolve reads the relay and the blob store — a configured custom relay
/// makes that a network round trip — and it used to run inside the reducer's
/// mutex on the main thread, queuing every `Tick` behind it. Now the lock is
/// held only to gather these handles; `run` does the waiting.
pub struct NappletOpenRequest {
    /// The pointer the open was asked for, as the Library and the review
    /// sheet spell it.
    pointer: String,
    addr: crate::napplet::NappletAddr,
    npub: String,
    grants: Option<crate::content::NappletGrants>,
    content: Arc<crate::content::Content>,
    host: Arc<crate::napplet::NappletHost>,
    rt: tokio::runtime::Handle,
    /// Where an update that declares more than was reviewed waits for the
    /// window's answer.
    updates: NappletUpdates,
}

impl NappletOpenRequest {
    /// The host and runtime this open runs on — for binding a NAP-INTENT
    /// token to the window once it opens.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn intent_context(&self) -> (Arc<crate::napplet::NappletHost>, tokio::runtime::Handle) {
        (self.host.clone(), self.rt.clone())
    }

    /// Resolve, open the session, and record any widening in the Library.
    ///
    /// Returns the opened napplet, whether the Library changed, and — when
    /// the served version declares something the user never reviewed — the
    /// review for the window to draw over the napplet. Blocks the calling
    /// thread; never call it on a Tokio worker.
    pub fn run(
        self,
    ) -> anyhow::Result<(
        crate::napplet::OpenedNapplet,
        bool,
        Option<crate::napplet::NappletReview>,
    )> {
        let opened = self
            .rt
            .block_on(self.host.open_with(&self.addr, self.grants.clone()))?;
        // The session may have been opened with more than was stored (a
        // reviewed domain this build newly implements). Record it, so the
        // sheet says what the app can do and the next open needs no widening.
        let mut changed = false;
        if let Some(stored) = &self.grants {
            if opened.grants != *stored {
                self.content.set_napplet_grants(
                    &self.npub,
                    self.addr.d_tag.as_deref(),
                    opened.grants.clone(),
                );
                changed = true;
            }
        }
        // The served version declares something the user never saw. It was
        // not granted; the window that asked draws the review over the
        // running napplet, and the answer (`AcceptNappletUpdate`) records the
        // new reviewed list and relaunches it with the grants. Nothing is
        // queued on the Apps screen: nobody is looking there, and a review
        // waiting in the shared slot used to refuse every NAP-LINK the
        // napplet made meanwhile.
        let key = napplet_update_key(&self.npub, self.addr.d_tag.as_deref());
        let review = (!opened.unreviewed.is_empty()).then(|| {
            tracing::info!(
                napplet = %self.addr.d_tag.as_deref().unwrap_or("<root>"),
                unreviewed = ?opened.unreviewed,
                "an update declares more than was reviewed; asking over its window"
            );
            update_review(&self.pointer, &opened)
        });
        let mut updates = self.updates.lock().unwrap();
        match &review {
            Some(review) => {
                updates.insert(key, review.clone());
            }
            // Current again (answered, or the update withdrawn): a review an
            // earlier open left must not be answerable any more.
            None => {
                updates.remove(&key);
            }
        }
        Ok((opened, changed, review))
    }
}

/// The review an open puts over its window when the served version declares
/// more than was reviewed.
///
/// What the sheet lists is what answering it grants: the declared domains
/// and the defaults, narrowed to this build — less anything the user
/// switched off, which the answer leaves off.
fn update_review(
    pointer: &str,
    opened: &crate::napplet::OpenedNapplet,
) -> crate::napplet::NappletReview {
    let grants = crate::napplet::effective_grants(&opened.requires)
        .into_iter()
        .filter(|d| !opened.grants.denied.contains(d))
        .collect();
    crate::napplet::NappletReview {
        pointer: pointer.to_string(),
        loading: false,
        installing: false,
        added: false,
        installed: true,
        // It opened, so its files are here.
        ready: true,
        unreviewed: opened.unreviewed.clone(),
        update_available: false,
        already_installed: false,
        title: opened.title.clone().unwrap_or_default(),
        description: opened.description.clone().unwrap_or_default(),
        requires: opened.requires.clone(),
        optional: opened.optional.clone(),
        unsupported: opened.unsupported.clone(),
        icon: opened.icon.clone(),
        grants,
        error: String::new(),
        intent_token: String::new(),
        manifest: None,
    }
}

/// The grants answering an update's review records: what the sheet showed
/// and the user allowed, with every earlier refusal kept, and the declared
/// list it showed as the new reviewed list.
fn answered_update(
    review: &crate::napplet::NappletReview,
    current: crate::content::NappletGrants,
    allowed: Vec<String>,
) -> crate::content::NappletGrants {
    let mut granted: Vec<String> = Vec::new();
    for domain in allowed {
        // Only what the sheet showed — which never includes a refusal.
        if review.grants.contains(&domain)
            && !current.denied.contains(&domain)
            && !granted.contains(&domain)
        {
            granted.push(domain);
        }
    }
    granted.sort();
    crate::content::NappletGrants {
        granted,
        denied: current.denied,
        reviewed: review.requires.clone(),
    }
}

/// NAP-INTENT's [`crate::intent::HintResolver`] over the same sources, and
/// the same offline-only rule, the install review fetches from: the
/// neighborhoods, the hint's relays, the user's.
struct HintSources {
    content: Arc<crate::content::Content>,
}

#[async_trait::async_trait]
impl crate::intent::HintResolver for HintSources {
    async fn contracts(
        &self,
        hint: &myco_napplet_runtime::nap::intent::HandlerHint,
    ) -> Option<Vec<myco_napplet_runtime::manifest::Archetype>> {
        let addr = crate::napplet::NappletAddr {
            author: nostr::PublicKey::from_hex(&hint.author).ok()?,
            d_tag: Some(hint.d_tag.clone()),
            relays: hint.relays.clone(),
        };
        let sources = napplet_sources(
            &addr,
            self.content
                .extension_source(crate::neighbor::extensions::NAPPLET_UPDATES),
            self.content.relay(),
            self.content.is_offline_only(),
        );
        for source in &sources {
            // Signature, author and `d` are checked here; the kind below.
            let Ok((event, _)) = crate::napplet::fetch_manifest(&addr, source.as_ref()).await
            else {
                continue;
            };
            if event.kind.as_u16() != myco_napplet_runtime::nap::intent::HINT_KIND {
                return None;
            }
            let manifest = myco_napplet_runtime::NappletManifest::from_event(event).ok()?;
            return Some(manifest.archetypes);
        }
        None
    }
}

/// Where to look for a napplet, in the order worth trying: the
/// neighborhoods where this device gets `napplet-updates` (`neighborhoods`,
/// from [`Content::extension_source`]) — a phone in reach may hold it, and a
/// napplet shared by a tap should not need the internet — then the
/// pointer's own relay hints, the author's NIP-65 relays and the defaults,
/// unless offline-only is on, when the neighborhoods are the only source,
/// as they are for every other acquisition path.
fn napplet_sources(
    addr: &crate::napplet::NappletAddr,
    neighborhoods: Option<Arc<dyn nsite_deck::seams::PeerSource>>,
    store: Arc<dyn nsite_deck::seams::RelayBackend>,
    offline_only: bool,
) -> Vec<Arc<dyn nsite_deck::seams::PeerSource>> {
    let mut sources: Vec<Arc<dyn nsite_deck::seams::PeerSource>> =
        neighborhoods.into_iter().collect();
    if offline_only {
        tracing::info!("offline-only: a napplet is asked of the neighborhoods only");
    } else {
        // A short grace: the newest version usually comes from the first
        // relay to answer, and the user is watching "Looking for this app".
        // The update check keeps the longer default.
        sources.push(Arc::new(
            addr.public_source(store)
                .with_first_answer_grace(Duration::from_millis(250)),
        ));
    }
    sources
}

/// What an answered install review records on the Library entry.
struct Install {
    npub: String,
    d_tag: Option<String>,
    title: Option<String>,
    shell_host: String,
    granted: Vec<String>,
    /// What the review offered and the user switched off: a decision, so a
    /// later open does not grant it as "reviewed but never decided".
    denied: Vec<String>,
    requires: Vec<String>,
    pointer: String,
    /// The roles the reviewed manifest declares, for the intent catalog.
    archetypes: Option<Vec<crate::content::LibraryArchetype>>,
}

impl Install {
    fn apply(&self, content: &Content) {
        tracing::info!(
            napplet = %self.d_tag.as_deref().unwrap_or("<root>"),
            granted = ?self.granted,
            reviewed = ?self.requires,
            title = %self.title.as_deref().unwrap_or(""),
            "installing napplet"
        );
        content.add_napplet_to_library(
            &self.npub,
            self.d_tag.as_deref(),
            self.title.as_deref(),
            &self.shell_host,
            self.granted.clone(),
            self.requires.clone(),
            &self.pointer,
            crate::content::now_secs(),
        );
        if !self.denied.is_empty() {
            content.set_napplet_grants(
                &self.npub,
                self.d_tag.as_deref(),
                crate::content::NappletGrants {
                    granted: self.granted.clone(),
                    denied: self.denied.clone(),
                    reviewed: self.requires.clone(),
                },
            );
        }
        if let Some(archetypes) = &self.archetypes {
            content.record_napplet_archetypes(
                &self.npub,
                self.d_tag.as_deref(),
                archetypes.clone(),
            );
        }
    }
}

/// What the review sheet offered that the user switched off before adding:
/// recorded as denied, which is what keeps it off at the next open.
fn switched_off(offered: &[String], granted: &[String]) -> Vec<String> {
    offered
        .iter()
        .filter(|d| !granted.contains(d))
        .cloned()
        .collect()
}

/// Close the review sheet for `pointer`, if it is still the one open.
fn clear_napplet_review(
    slot: &std::sync::Mutex<Option<crate::napplet::NappletReview>>,
    pointer: &str,
) {
    let mut slot = slot.lock().unwrap();
    if slot.as_ref().is_some_and(|r| r.pointer == pointer) {
        *slot = None;
    }
}

/// Land a finished install download in the review slot, if the sheet is still
/// the one it was for.
///
/// Success keeps the sheet up in its "added" state rather than closing it: a
/// sheet that simply vanished when the app landed read as nothing having
/// happened, and the user's next step is usually to open what they just
/// added. Failure turns it into the error screen. Returns whether the outcome
/// was kept.
fn settle_napplet_install(
    slot: &std::sync::Mutex<Option<crate::napplet::NappletReview>>,
    reviewed: crate::napplet::NappletReview,
    outcome: Result<(), String>,
) -> bool {
    let settled = match outcome {
        Ok(()) => crate::napplet::NappletReview {
            installing: false,
            added: true,
            error: String::new(),
            ..reviewed
        },
        Err(error) => crate::napplet::NappletReview {
            installing: false,
            error,
            ..reviewed
        },
    };
    settle_napplet_review(slot, settled)
}

/// Land a finished napplet fetch in the review slot — but only if the slot
/// still names the pointer the fetch was for.
///
/// The fetch runs for as long as its relays take, and the sheet it opened is
/// the user's to close: dismiss it, or ask for another napplet, and the slot
/// moves on (`None`, or another pointer). A result written unconditionally
/// re-opened a sheet the user had dismissed, or replaced the review of the
/// napplet they last asked for with an older one — install decisions taken
/// against the wrong review. Returns whether the outcome was kept.
fn settle_napplet_review(
    slot: &std::sync::Mutex<Option<crate::napplet::NappletReview>>,
    outcome: crate::napplet::NappletReview,
) -> bool {
    let mut slot = slot.lock().unwrap();
    if slot.as_ref().is_some_and(|r| r.pointer == outcome.pointer) {
        *slot = Some(outcome);
        true
    } else {
        tracing::info!(
            pointer = %outcome.pointer,
            "napplet fetch or download finished after its review was dismissed or moved on; result dropped"
        );
        false
    }
}

/// Add `warning` to the ones the UI shows (`AppState::error`).
#[cfg(target_os = "android")]
fn add_warning(warnings: &mut String, warning: String) {
    if !warnings.is_empty() {
        warnings.push_str("; ");
    }
    warnings.push_str(&warning);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("myco-test-{}-{}", std::process::id(), tag))
    }

    #[test]
    fn dormant_neighborhood_reads_share_one_disk_load() {
        use crate::neighbor::store;
        let dir = temp_dir("dormant-neighborhood-reads");
        std::fs::create_dir_all(&dir).unwrap();
        store::save(&store::path(&dir), &store::Store::default()).unwrap();
        let rt = AppRuntime::new(dir.to_str().unwrap(), "test");
        assert!(rt.link_service.is_some());
        assert!(rt.neighbors.is_none());
        let before = store::LOADS.with(|n| n.get());
        for _ in 0..16 {
            assert!(!rt.nearby_secret().is_empty());
            let view = rt.neighborhoods_view();
            assert!(!view.nearby.secret.is_empty());
        }
        assert_eq!(
            store::LOADS.with(|n| n.get()) - before,
            1,
            "dormant state and beacon reads must share one disk load"
        );
        assert!(
            rt.neighbors.is_none(),
            "reads must not build the napplet host"
        );
        drop(rt);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dormant_neighborhood_reads_follow_replacements_deletion_and_recovery() {
        use crate::neighbor::store;
        let dir = temp_dir("dormant-neighborhood-freshness");
        std::fs::create_dir_all(&dir).unwrap();
        let file = store::path(&dir);
        let id = crate::neighbor::NeighborhoodId::from_name("saved");
        let mut saved = store::Store::default();
        saved
            .neighborhoods
            .push(store::Record::new(id, "before", false));
        store::save(&file, &saved).unwrap();
        let rt = AppRuntime::new(dir.to_str().unwrap(), "test");
        let first = rt.dormant_neighborhoods();
        assert_eq!(first.records[0].name, "before");
        assert!(Arc::ptr_eq(&first, &rt.dormant_neighborhoods()));

        // Equal length AND mtime, but a replacement file: a timestamp/length
        // cache alone would retain the old name. No timing sleeps.
        let old = std::fs::File::open(&file).unwrap();
        let meta = old.metadata().unwrap();
        saved.neighborhoods[0].name = "after!".to_string();
        store::save(&file, &saved).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(meta.modified().unwrap()))
            .unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().len(), meta.len());
        assert_eq!(rt.dormant_neighborhoods().records[0].name, "after!");

        saved.nearby_off = true;
        store::save(&file, &saved).unwrap();
        assert!(rt.nearby_secret().is_empty());
        assert!(rt.neighborhoods_view().nearby.secret.is_empty());
        std::fs::remove_file(&file).unwrap();
        assert!(rt.dormant_neighborhoods().records.is_empty());
        assert!(!rt.nearby_secret().is_empty());
        let missing = rt.dormant_neighborhoods();
        assert!(Arc::ptr_eq(&missing, &rt.dormant_neighborhoods()));

        std::fs::write(&file, b"broken json").unwrap();
        assert!(rt.dormant_neighborhoods().records.is_empty());
        assert_eq!(
            std::fs::read(file.with_extension("json.bad")).unwrap(),
            b"broken json"
        );
        store::save(&file, &saved).unwrap();
        assert_eq!(rt.dormant_neighborhoods().records[0].name, "after!");
        assert!(rt.nearby_secret().is_empty());
        assert!(rt.neighbors.is_none());
        drop(rt);
        drop(old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dormant_neighborhood_snapshot_never_seeds_writable_host() {
        use crate::neighbor::store;
        let dir = temp_dir("dormant-neighborhood-activation");
        std::fs::create_dir_all(&dir).unwrap();
        let file = store::path(&dir);
        store::save(&file, &store::Store::default()).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "test");
        assert!(!rt.nearby_secret().is_empty());

        // Change the durable store after the snapshot, without another shell
        // read before activation. The writable host must reopen the latest
        // records AND tokens, never write a stale read snapshot over them.
        let id = crate::neighbor::NeighborhoodId::from_name("latest");
        let mut latest = store::Store {
            nearby_off: true,
            ..Default::default()
        };
        latest
            .neighborhoods
            .push(store::Record::new(id, "latest", false));
        let tokens = latest
            .tokens
            .entry("author:napplet".to_string())
            .or_default();
        tokens
            .neighborhoods
            .insert("retained-token".to_string(), id);
        store::save(&file, &latest).unwrap();
        let neighbors = rt.neighbors().expect("writable host");
        assert!(!neighbors.nearby_on());
        assert!(neighbors.records().iter().any(|r| r.id == id));
        assert!(rt.nearby_secret().is_empty());
        neighbors.set_nearby(true);
        assert!(
            !rt.nearby_secret().is_empty(),
            "live state supersedes the snapshot"
        );
        let before = store::LOADS.with(|n| n.get());
        for _ in 0..16 {
            rt.neighborhoods_view();
            rt.nearby_secret();
        }
        assert_eq!(
            store::LOADS.with(|n| n.get()),
            before,
            "live reads bypass disk entirely"
        );
        let after = store::load(&file);
        assert_eq!(after.tokens, latest.tokens);
        assert!(after.get(id).is_some());
        assert!(!after.nearby_off);
        drop(neighbors);
        drop(rt);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dormant_neighborhood_reads_retry_an_unquarantinable_store() {
        use crate::neighbor::store;
        let dir = temp_dir("dormant-neighborhood-retry");
        std::fs::create_dir_all(&dir).unwrap();
        let file = store::path(&dir);
        std::fs::write(&file, b"broken json").unwrap();
        // A nonempty directory blocks quarantine even when running as root.
        // The unchanged bad file must be retried, not memoized as empty.
        let bad = file.with_extension("json.bad");
        std::fs::create_dir(&bad).unwrap();
        std::fs::write(bad.join("keep"), b"preserve").unwrap();
        let rt = AppRuntime::new(dir.to_str().unwrap(), "test");
        let before = store::LOADS.with(|n| n.get());
        assert!(rt.dormant_neighborhoods().records.is_empty());
        assert!(rt.dormant_neighborhoods().records.is_empty());
        assert_eq!(store::LOADS.with(|n| n.get()) - before, 2);
        assert_eq!(std::fs::read(&file).unwrap(), b"broken json");
        let repaired = store::Store {
            nearby_off: true,
            ..Default::default()
        };
        store::save(&file, &repaired).unwrap();
        assert!(rt.nearby_secret().is_empty());
        assert_eq!(std::fs::read(bad.join("keep")).unwrap(), b"preserve");
        drop(rt);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The lane label Kotlin pushes and the instance the dial is routed to meet
    /// only at this function, and a mismatch is invisible until a handshake
    /// times out on a device: the peer would be dialled from a socket pinned to
    /// somebody else's data path.
    #[test]
    fn every_aware_slot_maps_to_its_own_instance() {
        for (slot, instance) in AWARE_UDP_INSTANCES.iter().enumerate() {
            assert_eq!(udp_instance_for_lane(&format!("aware{slot}")), *instance);
        }
        // Distinct instances, so distinct sockets — the whole point of the pool.
        let unique: std::collections::HashSet<_> = AWARE_UDP_INSTANCES.iter().collect();
        assert_eq!(unique.len(), AWARE_UDP_INSTANCES.len());
    }

    /// The pool follows the chipset, and the clamps exist because the number
    /// comes from outside: a report of 0 would leave the lane with no socket at
    /// all, and one larger than the name set would ask for an instance that was
    /// never bound.
    #[test]
    fn the_pool_is_sized_by_the_chipset_within_bounds() {
        assert_eq!(aware_udp_slots(Some(2)), 2); // Galaxy A52s
        assert_eq!(aware_udp_slots(Some(8)), 8); // Pixel 7 Pro
        assert_eq!(aware_udp_slots(None), AWARE_UDP_DEFAULT_SLOTS);
        assert_eq!(aware_udp_slots(Some(0)), 1);
        assert_eq!(
            aware_udp_slots(Some(255)),
            AWARE_UDP_INSTANCES.len() as u8,
            "a report beyond the names we have must not configure one we cannot pin"
        );
        // Whatever the size, every slot in it has an instance to name.
        for reported in 0..=12u8 {
            let slots = aware_udp_slots(Some(reported)) as usize;
            assert!(slots >= 1 && slots <= AWARE_UDP_INSTANCES.len());
            assert_eq!(
                udp_instance_for_lane(&format!("aware{}", slots - 1)),
                AWARE_UDP_INSTANCES[slots - 1]
            );
        }
    }

    /// The capability arrives from Kotlin as an action and has to survive a
    /// restart, because the pool is bound before it can be read again. The two
    /// halves meet at this JSON tag and nothing else checks it.
    #[test]
    fn a_reported_capability_persists_for_the_next_node_start() {
        let dir = temp_dir("aware-data-paths");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "test");

        let state = rt.dispatch_json(r#"{"type":"set_aware_data_paths","count":8}"#);
        assert!(
            !state.contains("invalid action JSON"),
            "the app's tag must deserialize: {state}"
        );
        assert_eq!(
            crate::settings_store::load(&dir).aware_data_paths,
            Some(8),
            "the count has to be on disk before the next node build reads it"
        );
        // Deliberately NOT resized under the running node: the reported pool is
        // what the node bound, because Kotlin allocates slots from it and a
        // slot with no instance behind it can never carry a peer.
        assert!(
            state.contains(&format!("\"slots\":{AWARE_UDP_DEFAULT_SLOTS}")),
            "a report must not resize the running pool: {state}"
        );

        // The next launch is where it lands.
        let mut relaunched = AppRuntime::new(dir.to_str().unwrap(), "test");
        assert!(
            relaunched.state_json().contains("\"slots\":8"),
            "the persisted count must size the pool at the next node start"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every default's pointer parses to a named napplet, no two defaults
    /// share an address, and the games and bitchat are among them.
    #[test]
    fn every_default_napplet_pointer_is_a_distinct_named_napplet() {
        let mut seen = std::collections::BTreeSet::new();
        for default in DEFAULT_NAPPLETS {
            let addr = crate::napplet::NappletAddr::parse(default.pointer)
                .unwrap_or_else(|e| panic!("{}: {e}", default.title));
            let d = addr.d_tag.clone().expect("a named napplet");
            assert!(
                seen.insert((addr.author, d)),
                "{} repeats an address",
                default.title
            );
        }
        for d in ["doodleduo", "minesweeper", "bitchat"] {
            assert!(seen.iter().any(|(_, t)| t == d), "{d} is a default");
        }
    }

    /// The bundled DingDong napplet is pinned on first run with the defaults
    /// granted, nothing denied, and the permissions Myco vetted it for as
    /// its reviewed list, marked preinstalled. The seed generates no user key
    /// (D3), runs once per install, and never re-seeds a napplet the user
    /// removed.
    #[test]
    fn dingdong_is_seeded_once_on_first_run() {
        use crate::content::LibraryKind;

        let dir = temp_dir("seed-dingdong");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");

        let dingdongs = |rt: &AppRuntime| {
            rt.content
                .as_ref()
                .expect("host content layer")
                .library_snapshot()
                .into_iter()
                .filter(|i| {
                    i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("dingdong")
                })
                .collect::<Vec<_>>()
        };

        let seeded = dingdongs(&rt);
        assert_eq!(seeded.len(), 1, "exactly one seeded entry: {seeded:?}");
        let item = &seeded[0];
        assert!(item.pinned);
        assert_eq!(item.title, "DingDong");
        assert_eq!(item.pointer, DEFAULT_NAPPLETS[0].pointer);
        assert_eq!(
            item.author_npub,
            "npub1hw6amg8p24ne08c9gdq8hhpqx0t0pwanpae9z25crn7m9uy7yarse465gr"
        );
        assert_eq!(
            item.reviewed,
            Vec::<String>::new(),
            "the seed records the expected set, and only that"
        );
        assert!(item.preinstalled);
        assert!(item.denied.is_empty());
        assert_eq!(item.granted, crate::napplet::effective_grants(&[]));
        assert!(dir.join("seeded-napplets").exists());

        // A fresh install also gets the defaults for new installs only.
        let chronofeed = rt
            .content
            .as_ref()
            .unwrap()
            .library_snapshot()
            .into_iter()
            .filter(|i| i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("chronofeed"))
            .count();
        assert_eq!(chronofeed, 1, "a fresh install did not get Chronofeed");
        let noris = rt
            .content
            .as_ref()
            .unwrap()
            .library_snapshot()
            .into_iter()
            .filter(|i| i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("noris"))
            .count();
        assert_eq!(noris, 1, "a fresh install did not get Noris");
        let composer = rt
            .content
            .as_ref()
            .unwrap()
            .library_snapshot()
            .into_iter()
            .filter(|i| i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("composer"))
            .count();
        assert_eq!(composer, 1, "a fresh install did not get Composer");

        // A second launch does not duplicate it.
        let relaunched = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        assert_eq!(dingdongs(&relaunched).len(), 1);

        // Removed by the user, it stays removed.
        rt.dispatch(NativeAppAction::ForgetNapplet {
            pointer: DEFAULT_NAPPLETS[0].pointer.to_string(),
        });
        let third = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        assert!(
            dingdongs(&third).is_empty(),
            "a removed default was re-seeded"
        );

        // Discover is seeded alongside it, unreviewed, and the marker names both.
        let discover = |rt: &AppRuntime| {
            rt.content
                .as_ref()
                .expect("host content layer")
                .library_snapshot()
                .into_iter()
                .filter(|i| {
                    i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("discover")
                })
                .collect::<Vec<_>>()
        };
        let seeded = discover(&third);
        assert_eq!(seeded.len(), 1, "Discover seeded: {seeded:?}");
        assert_eq!(seeded[0].reviewed, vec!["outbox", "theme"]);
        assert!(seeded[0].preinstalled);
        let marker = dir.join("seeded-napplets");
        let before = std::fs::read_to_string(&marker).unwrap();
        assert!(
            before.contains(":dingdong\n") && before.contains(":discover\n"),
            "{before}"
        );

        // Removed too, it stays removed, and the marker is left as it was.
        let mut third = third;
        third.dispatch(NativeAppAction::ForgetNapplet {
            pointer: DEFAULT_NAPPLETS[1].pointer.to_string(),
        });
        let fourth = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        assert!(
            discover(&fourth).is_empty(),
            "a removed Discover was re-seeded"
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), before);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `add_napplet_to_library` replaces the grants and the reviewed list, so
    /// a seed that ran over an installed DingDong would rewrite a review the
    /// user already gave. It must leave that entry alone and only write the
    /// marker.
    #[test]
    fn seeding_leaves_an_installed_napplet_alone() {
        let dir = temp_dir("seed-installed-napplet");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let content = rt.content.as_ref().expect("host content layer");

        let npub = "npub1hw6amg8p24ne08c9gdq8hhpqx0t0pwanpae9z25crn7m9uy7yarse465gr";
        let reviewed = crate::content::NappletGrants {
            granted: vec!["mesh".into()],
            denied: vec!["relay".into()],
            reviewed: vec!["mesh".into(), "relay".into()],
        };
        // The first launch already seeded it; make it look reviewed. The
        // reviewed list is written only by install review, so go through
        // that path, then record the decisions.
        assert!(content.napplet_grants(npub, Some("dingdong")).is_some());
        content.add_napplet_to_library(
            npub,
            Some("dingdong"),
            Some("DingDong"),
            "shell-host",
            reviewed.granted.clone(),
            reviewed.reviewed.clone(),
            DEFAULT_NAPPLETS[0].pointer,
            0,
        );
        content.set_napplet_grants(npub, Some("dingdong"), reviewed.clone());
        assert_eq!(
            content.napplet_grants(npub, Some("dingdong")),
            Some(reviewed.clone())
        );

        let marker = dir.join("seeded-napplets");
        std::fs::remove_file(&marker).unwrap();
        seed_default_napplets(content, rt.rt.as_ref().unwrap(), &dir);

        assert_eq!(
            content.napplet_grants(npub, Some("dingdong")),
            Some(reviewed),
            "the seed rewrote a review the user already gave"
        );
        assert!(marker.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The expected sets are keyed on the author and the `d` tag together.
    #[test]
    fn a_defaults_expected_set_belongs_to_its_author_only() {
        use nostr::nips::nip19::ToBech32;
        let appstore = crate::napplet::NappletAddr::parse(DEFAULT_NAPPLETS[1].pointer).unwrap();
        let npub = appstore.author.to_bech32().unwrap();
        assert_eq!(
            default_napplet_expected(&npub, Some("discover")),
            Some(vec!["outbox".into(), "theme".into()])
        );
        assert_eq!(default_napplet_expected(&npub, Some("other")), None);
        let stranger = nostr::Keys::generate().public_key().to_bech32().unwrap();
        assert_eq!(default_napplet_expected(&stranger, Some("discover")), None);
    }

    /// A device seeded before this change holds its defaults with an empty
    /// reviewed list and no preinstalled mark — the shape that made an
    /// AppStore update withhold `outbox` and ask on a screen nobody was
    /// looking at. The next launch adopts it; an entry the user reviewed
    /// themselves is theirs and is left alone.
    #[test]
    fn a_legacy_seeded_default_is_adopted_on_startup() {
        use crate::content::{LibraryItem, LibraryKind};
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("seed-legacy-adopt");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let entry = |pointer: &str, reviewed: &[&str]| {
            let addr = crate::napplet::NappletAddr::parse(pointer).unwrap();
            LibraryItem {
                author_npub: addr.author.to_bech32().unwrap(),
                d_tag: addr.d_tag.clone(),
                title: String::new(),
                url_host: "shell-host".into(),
                pinned: true,
                added_at: 0,
                kind: LibraryKind::Napplet,
                granted: crate::napplet::effective_grants(&[]),
                denied: vec!["link".into()],
                pointer: pointer.to_string(),
                reviewed: reviewed.iter().map(|d| d.to_string()).collect(),
                preinstalled: false,
                archetypes: None,
            }
        };
        // AppStore as an old seed left it; DingDong reviewed by the user.
        let library = vec![
            entry(DEFAULT_NAPPLETS[1].pointer, &[]),
            entry(DEFAULT_NAPPLETS[0].pointer, &["theme"]),
        ];
        let mut json = serde_json::to_value(&library).unwrap();
        // Written by a build that had no `preinstalled` key at all.
        for item in json.as_array_mut().unwrap() {
            item.as_object_mut().unwrap().remove("preinstalled");
        }
        std::fs::write(dir.join("library.json"), json.to_string()).unwrap();
        let marker: String = library
            .iter()
            .map(|i| format!("{}:{}\n", i.author_npub, i.d_tag.as_deref().unwrap()))
            .collect();
        std::fs::write(dir.join("seeded-napplets"), marker).unwrap();

        let rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let napplets: Vec<_> = rt
            .content
            .as_ref()
            .unwrap()
            .library_snapshot()
            .into_iter()
            .filter(|i| i.kind == LibraryKind::Napplet)
            .collect();
        let appstore = napplets
            .iter()
            .find(|i| i.d_tag.as_deref() == Some("discover"))
            .unwrap();
        assert!(appstore.preinstalled);
        assert_eq!(appstore.reviewed, vec!["outbox", "theme"]);
        assert_eq!(
            appstore.granted,
            crate::napplet::effective_grants(&[]),
            "adoption grants nothing by itself"
        );
        assert_eq!(
            appstore.denied,
            vec!["link".to_string()],
            "a refusal was undone"
        );

        let dingdong = napplets
            .iter()
            .find(|i| i.d_tag.as_deref() == Some("dingdong"))
            .unwrap();
        assert!(!dingdong.preinstalled, "a reviewed entry was adopted");
        assert_eq!(dingdong.reviewed, vec!["theme".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An open whose served version declares more than was reviewed hands
    /// the review to the window that opened it — never to the Apps screen's
    /// slot, where it used to wait unseen and refuse the napplet's links.
    /// Once the answer is recorded, the next open has nothing to ask and the
    /// pending review is gone.
    #[test]
    fn an_update_review_goes_to_the_window_not_the_apps_screen() {
        use myco_napplet_runtime::testing::NappletBuilder;
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("update-review-window");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let content = rt.content.clone().unwrap();
        let napplet = NappletBuilder::new()
            .d_tag(Some("chat"))
            .requires(&["outbox", "theme"])
            .build();
        let handle = rt.rt.as_ref().unwrap().handle().clone();
        handle.block_on(async {
            for (_, bytes) in &napplet.blobs {
                content.blobs().put(bytes).await.unwrap();
            }
            content
                .relay()
                .publish(napplet.manifest.clone())
                .await
                .unwrap();
        });
        let npub = napplet.author.to_bech32().unwrap();
        let pointer = format!("{npub}:chat");
        content.add_napplet_to_library(
            &npub,
            Some("chat"),
            Some("Chat"),
            "shell-host",
            crate::napplet::effective_grants(&["theme".to_string()]),
            vec!["theme".to_string()],
            &pointer,
            0,
        );

        let (opened, _, review) = rt.prepare_open_napplet(&pointer).unwrap().run().unwrap();
        assert_eq!(opened.unreviewed, vec!["outbox".to_string()]);
        let review = review.expect("no review for the window");
        assert_eq!(review.unreviewed, vec!["outbox".to_string()]);
        assert!(review.grants.contains(&"outbox".to_string()));
        assert!(rt.napplet_review.lock().unwrap().is_none());
        assert_eq!(rt.napplet_updates.lock().unwrap().len(), 1);

        rt.dispatch(NativeAppAction::AcceptNappletUpdate {
            pointer: pointer.clone(),
            granted: review.grants.clone(),
        });
        let (opened, _, review) = rt.prepare_open_napplet(&pointer).unwrap().run().unwrap();
        assert!(review.is_none());
        assert!(opened.granted().contains(&"outbox".to_string()));
        assert!(rt.napplet_updates.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Answering an update's review over the napplet's window records the
    /// new reviewed list and what the sheet showed, keeps every refusal, and
    /// answers only the review an open left — once.
    #[test]
    fn answering_an_update_review_records_it_and_keeps_refusals() {
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("accept-update");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let content = rt.content.clone().unwrap();
        let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
        let pointer = format!("{npub}:chat");
        content.add_napplet_to_library(
            &npub,
            Some("chat"),
            Some("Chat"),
            "shell-host",
            crate::napplet::effective_grants(&["theme".to_string()]),
            vec!["theme".to_string()],
            &pointer,
            0,
        );
        let mut grants = content.napplet_grants(&npub, Some("chat")).unwrap();
        grants.set("mesh", false);
        content.set_napplet_grants(&npub, Some("chat"), grants);

        // Nothing pending: an answer does nothing.
        rt.dispatch(NativeAppAction::AcceptNappletUpdate {
            pointer: pointer.clone(),
            granted: vec!["outbox".into()],
        });
        assert!(!content
            .napplet_grants(&npub, Some("chat"))
            .unwrap()
            .granted
            .contains(&"outbox".to_string()));

        // What an open found: v2 declares `outbox` as well.
        let requires = vec!["outbox".to_string(), "theme".to_string()];
        let review = crate::napplet::NappletReview {
            pointer: pointer.clone(),
            loading: false,
            installing: false,
            added: false,
            installed: true,
            ready: true,
            unreviewed: vec!["outbox".into()],
            update_available: false,
            already_installed: false,
            title: "Chat".into(),
            description: String::new(),
            grants: crate::napplet::effective_grants(&requires)
                .into_iter()
                .filter(|d| d != "mesh")
                .collect(),
            requires: requires.clone(),
            optional: Vec::new(),
            unsupported: Vec::new(),
            icon: None,
            error: String::new(),
            intent_token: String::new(),
            manifest: None,
        };
        rt.napplet_updates
            .lock()
            .unwrap()
            .insert(napplet_update_key(&npub, Some("chat")), review);

        rt.dispatch(NativeAppAction::AcceptNappletUpdate {
            pointer: pointer.clone(),
            // `mesh` was switched off and `shell` was never on the sheet.
            granted: vec![
                "outbox".into(),
                "theme".into(),
                "mesh".into(),
                "shell".into(),
            ],
        });
        let now = content.napplet_grants(&npub, Some("chat")).unwrap();
        assert_eq!(now.granted, vec!["outbox".to_string(), "theme".to_string()]);
        assert_eq!(now.denied, vec!["mesh".to_string()]);
        assert_eq!(now.reviewed, requires);
        assert!(rt.napplet_updates.lock().unwrap().is_empty());
        assert!(
            rt.napplet_review.lock().unwrap().is_none(),
            "an update review reached the Apps screen's slot"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A device seeded before Discover joined the defaults carries the legacy
    /// `1` marker. On upgrade it gets Discover, while a DingDong the user
    /// removed stays removed.
    #[test]
    fn a_new_default_reaches_an_install_seeded_before_it() {
        use crate::content::LibraryKind;

        let dir = temp_dir("seed-upgrade");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // An install from before: DingDong seeded, then removed by the user.
        std::fs::write(dir.join("seeded-napplets"), b"1\n").unwrap();

        let rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let napplets: Vec<_> = rt
            .content
            .as_ref()
            .expect("host content layer")
            .library_snapshot()
            .into_iter()
            .filter(|i| i.kind == LibraryKind::Napplet)
            .collect();
        let mut tags: Vec<_> = napplets.iter().map(|i| i.d_tag.as_deref()).collect();
        tags.sort();
        assert_eq!(
            tags,
            vec![Some("discover")],
            "only the new default is seeded; the removed one stays removed, \
             and one for new installs only is not seeded here"
        );
        let appstore = napplets
            .iter()
            .find(|i| i.d_tag.as_deref() == Some("discover"))
            .unwrap();
        assert_eq!(appstore.title, "AppStore");
        assert_eq!(appstore.reviewed, vec!["outbox", "theme"]);

        let marker = std::fs::read_to_string(dir.join("seeded-napplets")).unwrap();
        assert!(
            marker.contains(":dingdong\n")
                && marker.contains(":discover\n")
                && marker.contains(":chronofeed\n")
                && marker.contains(":noris\n")
                && marker.contains(":composer\n"),
            "{marker}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A radio from before the pool existed pushes a bare `"aware"` and listens
    /// on the base port, which is slot 0's — so that is where it belongs.
    #[test]
    fn a_bare_aware_lane_takes_slot_zero() {
        assert_eq!(udp_instance_for_lane("aware"), AWARE_UDP_INSTANCES[0]);
    }

    /// Everything else is the AP lane. A slot past the end of the pool means
    /// Kotlin and this file disagree about its size; it must not be routed to
    /// an Aware socket that does not exist.
    #[test]
    fn unknown_lanes_fall_back_to_the_lan_instance() {
        for lane in ["udp", "", "aware9", "awares", "lan"] {
            assert_eq!(udp_instance_for_lane(lane), LAN_UDP_INSTANCE);
        }
    }

    /// The Dev tab reports which *radio* saw a peer, which is one fact however
    /// many sockets the lane owns — so the slot digits come off before the lane
    /// is recorded.
    #[test]
    fn lane_family_strips_the_slot() {
        assert_eq!(lane_family("aware0"), "aware");
        assert_eq!(lane_family("aware3"), "aware");
        assert_eq!(lane_family("aware"), "aware");
        assert_eq!(lane_family("udp"), "udp");
        // All digits: nothing to strip down to, so it is left alone rather than
        // recorded as an empty lane.
        assert_eq!(lane_family("42"), "42");
    }

    /// The action tag the app sends has to be the one the reducer accepts.
    ///
    /// It was not: the helper sent `"SetCustomRelay"` while the enum is tagged
    /// snake_case, so every save was rejected as an unparseable action and the
    /// setting silently never persisted. Nothing in Rust or Kotlin catches that
    /// on its own — the two halves only meet at this string.
    #[test]
    fn saving_a_custom_relay_persists_it() {
        let dir = temp_dir("set-custom-relay");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "test");

        // Exactly the JSON `NativeActions.setCustomRelay` builds.
        let state = rt.dispatch_json(r#"{"type":"set_custom_relay","url":"ws://10.0.0.5:4869"}"#);
        assert!(
            !state.contains("invalid action JSON"),
            "the app's tag must deserialize: {state}"
        );
        assert_eq!(
            crate::settings_store::load(&dir).relay_url().as_deref(),
            Some("ws://10.0.0.5:4869"),
            "the URL must reach settings.json"
        );

        // And an empty URL clears it, which is how the dialog goes back to the
        // built-in store.
        // The Blossom setting shares the file, so saving one must not clear the
        // other — a read-modify-write, not a fresh struct.
        rt.dispatch_json(r#"{"type":"set_custom_blossom","url":"http://10.0.0.5:24242"}"#);
        let both = crate::settings_store::load(&dir);
        assert_eq!(both.relay_url().as_deref(), Some("ws://10.0.0.5:4869"));
        assert_eq!(both.blossom_url().as_deref(), Some("http://10.0.0.5:24242"));

        rt.dispatch_json(r#"{"type":"set_custom_relay","url":""}"#);
        let after = crate::settings_store::load(&dir);
        assert!(after.relay_url().is_none());
        assert_eq!(
            after.blossom_url().as_deref(),
            Some("http://10.0.0.5:24242"),
            "clearing the relay must leave the blob store alone"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identity_generates_persists_and_is_stable() {
        let dir = temp_dir("identity");
        let _ = std::fs::remove_dir_all(&dir);

        let first = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let s1 = first.state();
        assert!(s1.error.is_empty(), "startup error: {}", s1.error);
        assert!(
            s1.identity.own_npub.starts_with("npub1"),
            "npub: {}",
            s1.identity.own_npub
        );
        assert_eq!(s1.identity.own_pubkey_hex.len(), 64);
        assert!(s1.identity.fips_addr.ends_with(".fips"));
        assert!(!s1.ble.enabled, "BLE off until SetBleEnabled");
        assert!(s1.ble_peers.is_empty());

        // Second launch on the same dir must reuse the persisted key.
        let second = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        assert_eq!(s1.identity.own_npub, second.state().identity.own_npub);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reducer_rev_and_bad_action() {
        let dir = temp_dir("reducer");
        let _ = std::fs::remove_dir_all(&dir);
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");

        let rev0 = rt.state().rev;
        rt.dispatch(NativeAppAction::GetState);
        assert_eq!(rt.state().rev, rev0, "GetState must not bump rev");
        rt.dispatch(NativeAppAction::Tick);
        assert_eq!(rt.state().rev, rev0 + 1, "Tick must bump rev");

        let json = rt.dispatch_json("not json");
        assert!(json.contains("invalid action JSON"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_ble_enabled_toggles_state() {
        let dir = temp_dir("ble");
        let _ = std::fs::remove_dir_all(&dir);
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");

        assert!(!rt.state().ble.enabled);
        rt.dispatch(NativeAppAction::SetBleEnabled { enabled: true });
        assert!(
            rt.state().ble.enabled,
            "SetBleEnabled true should flip the switch"
        );
        rt.dispatch(NativeAppAction::SetBleEnabled { enabled: false });
        assert!(!rt.state().ble.enabled);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn node_starts_and_stops_on_host() {
        let dir = temp_dir("node-start");
        let _ = std::fs::remove_dir_all(&dir);
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");

        // Default config has no transports + no TUN, so start() just sets up the
        // node's internal machinery — no network binding. Verifies the embed.
        rt.dispatch(NativeAppAction::StartNode);
        let s = rt.state();
        assert!(s.error.is_empty(), "start error: {}", s.error);
        assert!(s.node.running, "node should be running after StartNode");

        rt.dispatch(NativeAppAction::StopNode);
        assert!(
            !rt.state().node.running,
            "node should be stopped after StopNode"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wait for the detached stop watchdog to report the old node down.
    /// Generous: the point is to catch "never finishes", not to time it.
    fn await_stopped(rt: &AppRuntime) {
        let deadline = Instant::now() + NODE_STOP_TIMEOUT + Duration::from_secs(5);
        while rt.stopping.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `StopNode` must actually take the node down, and must do it gracefully —
    /// the loop task has to run to completion (rx-loop drain →
    /// `Node::finish_shutdown` → `Transport::stop`), not be aborted.
    ///
    /// Aborting is what the old code did, and it is why two nodes could be live
    /// in one process: the BLE accept / scan+probe / advertiser tasks hold `Arc`
    /// clones and survive their parent, so nothing but `finish_shutdown` stops
    /// them. There is no BLE transport on the host, so what this pins down is
    /// the sequencing: the stop completes on its own well inside
    /// [`NODE_STOP_TIMEOUT`], i.e. the last-resort abort never had to fire.
    #[test]
    fn stopping_the_node_completes_the_loop_task_rather_than_aborting_it() {
        let dir = temp_dir("node-graceful-stop");
        let _ = std::fs::remove_dir_all(&dir);
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");

        rt.dispatch(NativeAppAction::StartNode);
        assert!(rt.state().node.running, "node should be running");

        let stopped_at = Instant::now();
        rt.dispatch(NativeAppAction::StopNode);
        await_stopped(&rt);

        assert!(
            !rt.stopping.load(Ordering::Acquire),
            "the graceful stop never finished — the watchdog would have had to abort"
        );
        assert!(
            stopped_at.elapsed() < NODE_STOP_TIMEOUT,
            "stop took {:?}, which means the last-resort abort fired",
            stopped_at.elapsed()
        );
        assert!(
            rt.loop_task.is_none() && rt.shutdown_tx.is_none(),
            "the loop task and its shutdown signal must be released by StopNode"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `StartNode` that lands while the previous node is still draining must
    /// be queued, not honoured. Honouring it is the bug: two nodes in one
    /// process, both driving the single Kotlin BLE radio, with the UI reading
    /// the idle one.
    ///
    /// The gate is driven directly here rather than by racing a real drain —
    /// on the host, with no transports and no peers, the drain finishes in
    /// microseconds and the window would be untestable.
    #[test]
    fn a_start_during_a_drain_is_queued_until_the_old_node_is_down() {
        let dir = temp_dir("node-restart-gate");
        let _ = std::fs::remove_dir_all(&dir);
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");

        // Stand in for "the previous node is still tearing down".
        rt.stopping.store(true, Ordering::Release);

        rt.dispatch(NativeAppAction::StartNode);
        assert!(
            !rt.node_running && rt.loop_task.is_none(),
            "no second node may be built while the first one's transports are up"
        );
        assert!(
            rt.start_pending,
            "the start must be remembered, not dropped"
        );
        let status = rt.state().node.status_text;
        assert!(
            status.contains("draining"),
            "the UI needs to see the restart in flight, got: {status}"
        );

        // A state read while still draining must not start it either.
        let _ = rt.state_json();
        assert!(!rt.node_running, "still draining — still no node");

        // The watchdog's release edge.
        rt.stopping.store(false, Ordering::Release);
        let _ = rt.state_json();
        assert!(
            rt.node_running && rt.loop_task.is_some(),
            "the queued start must be replayed once the old node is down"
        );
        assert!(!rt.start_pending, "the queued start must be consumed");

        rt.dispatch(NativeAppAction::StopNode);
        await_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An off→on cycle must leave exactly one node behind. Same shape as the
    /// mesh toggle on the device: stop, then start again immediately.
    #[test]
    fn an_off_on_cycle_leaves_one_node() {
        let dir = temp_dir("node-off-on");
        let _ = std::fs::remove_dir_all(&dir);
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");

        rt.dispatch(NativeAppAction::StartNode);
        assert!(rt.state().node.running);

        rt.dispatch(NativeAppAction::StopNode);
        // The toggle's own start, fired before the drain can possibly be done.
        rt.dispatch(NativeAppAction::StartNode);
        assert!(
            rt.node_running || rt.start_pending,
            "the restart is either immediate or queued, never lost"
        );

        // Drive the 1Hz poll the UI would be doing.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !rt.node_running && Instant::now() < deadline {
            let _ = rt.state_json();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(rt.node_running, "the node must come back after an off→on");
        assert!(!rt.start_pending);
        assert!(
            !rt.stopping.load(Ordering::Acquire),
            "the old node must be down before the new one exists"
        );

        rt.dispatch(NativeAppAction::StopNode);
        await_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Which of the node's subsystems Myco runs itself, and which it now
    /// depends on the node to run. Getting either wrong is silent.
    ///
    /// The TUN stays app-owned: the VpnService holds the fd, so a system TUN
    /// would be a second, competing packet plane.
    ///
    /// `dns` is now **on**, and that is the inversion. Myco used to answer
    /// `.fips` itself and push each resolved identity into the node over a
    /// channel; the responder's own start-up clobbered the receiver on that
    /// channel, so route warming silently stopped and the first packet to a
    /// freshly-resolved `<npub>.fips` came back "No route". The fix then was to
    /// switch the responder off. The fix now is the opposite: the responder
    /// runs, publishes where it bound, and Myco forwards `.fips` queries to it
    /// — so registering the identity is the responder's own side effect and
    /// there is no app-owned channel left to clobber.
    ///
    /// `control` is on because peer state and every platform peer push ride it.
    #[test]
    fn node_config_matches_who_owns_each_subsystem() {
        let dir = temp_dir("owned-subsystems");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp data dir");

        let node = AppRuntime::build_node(dir.to_str().unwrap(), false, AWARE_UDP_DEFAULT_SLOTS)
            .expect("node builds with a fresh identity");
        let config = node.config();

        assert!(
            config.dns.enabled,
            "fips's DNS responder must be on — Myco proxies `.fips` queries to \
             it, and answering them is what warms the route"
        );
        assert!(
            !config.tun.enabled,
            "the TUN is app-owned (VpnService holds the fd)"
        );
        assert!(
            config.node.control.enabled,
            "peer state and platform peer pushes both ride the control socket"
        );
        assert_eq!(
            config.node.control.socket_path,
            crate::control_client::socket_path(dir.to_str().unwrap()),
            "the default path resolves to /run, $XDG_RUNTIME_DIR or /tmp — none \
             writable by an Android app UID"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A broken peer feed must not look like an empty room. Three consecutive
    /// failures is the threshold; below it the banner stays clean, because the
    /// socket is bound inside `run_rx_loop` and the first tick after StartNode
    /// legitimately races it.
    #[test]
    fn a_sustained_peer_feed_failure_reaches_the_error_banner() {
        let dir = temp_dir("peer-feed-health");
        let _ = std::fs::remove_dir_all(&dir);
        let rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");

        assert!(rt.state().error.is_empty(), "healthy by default");

        {
            let mut health = rt.peer_feed.lock().unwrap();
            health.consecutive_failures = PEER_FEED_FAILURES_BEFORE_ERROR - 1;
            health.last_error = "connect: No such file or directory".to_string();
        }
        assert!(
            rt.state().error.is_empty(),
            "a startup-window failure must not shout"
        );

        rt.peer_feed.lock().unwrap().consecutive_failures = PEER_FEED_FAILURES_BEFORE_ERROR;
        let error = rt.state().error;
        assert!(
            error.contains("peer state unavailable"),
            "sustained failure must be visible, got: {error}"
        );
        assert!(
            error.contains("No such file or directory"),
            "the reason must survive into the banner, got: {error}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A review with no manifest behind it has nothing to download and no
    /// answer to record — an update declaring more than was reviewed is
    /// answered over the napplet's window now (`AcceptNappletUpdate`), not
    /// here. Add closes the sheet and installs nothing.
    #[test]
    fn adding_from_a_review_without_a_manifest_installs_nothing() {
        use crate::content::LibraryKind;
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("install-no-manifest");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
        let pointer = format!("{npub}:wider");
        let mut review = review_for(&pointer, false);
        review.requires = vec!["relay".to_string(), "outbox".to_string()];
        *rt.napplet_review.lock().unwrap() = Some(review);

        rt.dispatch(NativeAppAction::InstallNapplet {
            pointer: pointer.clone(),
            granted: vec!["relay".to_string(), "outbox".to_string()],
        });

        assert!(
            rt.napplet_review.lock().unwrap().is_none(),
            "the sheet is still open"
        );
        let installed = rt
            .content
            .as_ref()
            .unwrap()
            .library_snapshot()
            .into_iter()
            .any(|i| i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("wider"));
        assert!(!installed, "a review with no manifest installed something");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review says whether the napplet is already in the Library — the same
    /// author and `d` tag — and, when it is, what the reviewed manifest would
    /// add that the installed copy never asked about.
    #[test]
    fn a_review_knows_whether_the_napplet_is_installed() {
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("review-installed");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let content = rt.content.as_ref().unwrap();
        let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
        content.add_napplet_to_library(
            &npub,
            Some("chat"),
            Some("Chat"),
            "shell-host",
            crate::napplet::effective_grants(&["relay".to_string()]),
            vec!["relay".to_string()],
            &format!("{npub}:chat"),
            0,
        );
        let standing = |pointer: &str, requires: &[&str]| {
            let addr = crate::napplet::NappletAddr::parse(pointer).unwrap();
            let requires: Vec<String> = requires.iter().map(|r| r.to_string()).collect();
            crate::napplet::library_standing(content, &addr, &requires)
        };

        // Installed, and the manifest asks for nothing new.
        assert_eq!(
            standing(&format!("{npub}:chat"), &["relay"]),
            (true, vec![])
        );
        // Installed, and an update declares more: still something to review.
        assert_eq!(
            standing(&format!("{npub}:chat"), &["relay", "outbox"]),
            (true, vec!["outbox".to_string()])
        );
        // A domain the user switched off is a decision, not something new.
        let mut grants = content.napplet_grants(&npub, Some("chat")).unwrap();
        grants.set("outbox", false);
        content.set_napplet_grants(&npub, Some("chat"), grants);
        assert_eq!(
            standing(&format!("{npub}:chat"), &["relay", "outbox"]),
            (true, vec![])
        );
        // Another `d` tag from the same author is another napplet.
        assert_eq!(
            standing(&format!("{npub}:other"), &["relay"]),
            (false, vec![])
        );
        // And a stranger's is not installed at all.
        let stranger = nostr::Keys::generate().public_key().to_bech32().unwrap();
        assert_eq!(
            standing(&format!("{stranger}:chat"), &["relay"]),
            (false, vec![])
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Add on an installed napplet with nothing new to review, and no fresh
    /// manifest to download, records nothing — the user's switches since
    /// install stay as they are — and closes the sheet.
    #[test]
    fn adding_an_installed_napplet_again_changes_nothing() {
        use crate::content::LibraryKind;
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("install-already-installed");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
        let pointer = format!("{npub}:chat");
        let content = rt.content.clone().unwrap();
        content.add_napplet_to_library(
            &npub,
            Some("chat"),
            Some("Chat"),
            "shell-host",
            vec!["shell".to_string()],
            vec!["relay".to_string()],
            &pointer,
            0,
        );
        let mut review = review_for(&pointer, false);
        review.installed = true;
        review.requires = vec!["relay".to_string()];
        *rt.napplet_review.lock().unwrap() = Some(review);

        rt.dispatch(NativeAppAction::InstallNapplet {
            pointer: pointer.clone(),
            granted: vec!["shell".to_string(), "relay".to_string()],
        });

        assert!(rt.napplet_review.lock().unwrap().is_none());
        let item = content
            .library_snapshot()
            .into_iter()
            .find(|i| i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("chat"))
            .unwrap();
        assert_eq!(
            item.granted,
            vec!["shell".to_string()],
            "the grants were rewritten"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "Not on this phone — hold to reload" goes through the review sheet:
    /// an installed napplet with nothing new to review still downloads, and
    /// the user's grants are left as they are.
    #[test]
    fn reloading_an_installed_napplet_downloads_and_keeps_grants() {
        use crate::content::LibraryKind;
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("reload-installed");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let keys = nostr::Keys::generate();
        let npub = keys.public_key().to_bech32().unwrap();
        let pointer = format!("{npub}:chat");
        let content = rt.content.clone().unwrap();
        content.add_napplet_to_library(
            &npub,
            Some("chat"),
            Some("Chat"),
            "shell-host",
            vec!["shell".to_string()],
            vec!["relay".to_string()],
            &pointer,
            0,
        );
        let manifest = nostr::EventBuilder::new(nostr::Kind::Custom(35129), "")
            .tag(nostr::Tag::identifier("chat"))
            .sign_with_keys(&keys)
            .unwrap();
        let mut review = review_for(&pointer, false);
        review.installed = true;
        review.requires = vec!["relay".to_string()];
        review.manifest = Some(manifest);
        *rt.napplet_review.lock().unwrap() = Some(review);

        rt.dispatch(NativeAppAction::InstallNapplet {
            pointer: pointer.clone(),
            granted: vec!["shell".to_string(), "relay".to_string()],
        });

        // The download started rather than being dropped: the sheet stays up,
        // "Adding…" (or already reporting how the download went), where a
        // refused reload closes it on the spot.
        let started = rt.napplet_review.lock().unwrap().clone();
        assert!(
            started
                .as_ref()
                .is_some_and(|r| r.installing || !r.error.is_empty()),
            "an installed napplet's reload was refused: {started:?}"
        );
        // ...and nothing it records can touch the grants.
        let item = content
            .library_snapshot()
            .into_iter()
            .find(|i| i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("chat"))
            .unwrap();
        assert_eq!(item.granted, vec!["shell".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What is switched off on the install sheet is recorded as denied, not
    /// left as "reviewed but never decided" — which the next open would
    /// grant (`open_inner` widens over reviewed domains that are neither
    /// granted nor denied).
    #[test]
    fn what_is_switched_off_at_install_stays_off() {
        use nostr::nips::nip19::ToBech32;

        let offered: Vec<String> = ["identity", "relay", "mesh"].map(String::from).to_vec();
        let granted: Vec<String> = ["identity", "mesh"].map(String::from).to_vec();
        assert_eq!(switched_off(&offered, &granted), vec!["relay".to_string()]);
        assert!(switched_off(&offered, &offered).is_empty());

        let dir = temp_dir("install-switched-off");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let content = rt.content.clone().unwrap();
        let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
        Install {
            npub: npub.clone(),
            d_tag: Some("chat".to_string()),
            title: Some("Chat".to_string()),
            shell_host: "shell-host".to_string(),
            granted: granted.clone(),
            denied: switched_off(&offered, &granted),
            requires: vec!["mesh".to_string()],
            pointer: format!("{npub}:chat"),
            archetypes: None,
        }
        .apply(&content);

        let grants = content.napplet_grants(&npub, Some("chat")).unwrap();
        assert_eq!(grants.granted, granted);
        assert_eq!(grants.denied, vec!["relay".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A download that lands leaves the sheet up in its "added" state — not
    /// cleared, which read as nothing having happened — and it stays until
    /// the user closes it. Add is not taken a second time from it.
    #[test]
    fn a_landed_install_keeps_the_sheet_up_until_dismissed() {
        use crate::content::LibraryKind;
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("install-added");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        // A pointer that parses, so the Add below gets as far as the guard:
        // with no manifest on the review, an Add that got past it would record
        // the install and close the sheet on the spot.
        let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
        let pointer = format!("{npub}:chat");
        let mut reviewed = review_for(&pointer, false);
        reviewed.title = "Chat".to_string();
        let mut installing = reviewed.clone();
        installing.installing = true;
        *rt.napplet_review.lock().unwrap() = Some(installing);

        assert!(settle_napplet_install(&rt.napplet_review, reviewed, Ok(())));
        let added = rt
            .napplet_review
            .lock()
            .unwrap()
            .clone()
            .expect("the sheet closed when the app landed");
        assert!(added.added && !added.installing && added.error.is_empty());
        assert_eq!(added.title, "Chat", "the sheet lost what it was about");

        // A stray Add on the added sheet starts nothing.
        rt.dispatch(NativeAppAction::InstallNapplet {
            pointer: pointer.clone(),
            granted: vec!["shell".to_string()],
        });
        let still = rt
            .napplet_review
            .lock()
            .unwrap()
            .clone()
            .expect("a second Add on the added sheet went through");
        assert!(still.added && !still.installing);
        assert!(
            !rt.content
                .as_ref()
                .unwrap()
                .library_snapshot()
                .iter()
                .any(|i| i.kind == LibraryKind::Napplet && i.d_tag.as_deref() == Some("chat")),
            "a second Add on the added sheet recorded an install"
        );

        rt.dispatch(NativeAppAction::DismissNappletReview);
        assert!(rt.napplet_review.lock().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An added sheet is a confirmation, not a question: asking for another
    /// napplet — a scan, or a napplet's link — replaces it at once.
    #[test]
    fn a_new_review_replaces_an_added_one() {
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("review-replaces-added");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
        *rt.napplet_review.lock().unwrap() = Some(crate::napplet::NappletReview {
            added: true,
            ..review_for(&format!("{npub}:chat"), false)
        });

        let next = format!("{npub}:other");
        rt.dispatch(NativeAppAction::FetchNapplet {
            pointer: next.clone(),
        });
        let current = rt.napplet_review.lock().unwrap().clone().unwrap();
        assert_eq!(current.pointer, next);
        assert!(
            !current.added,
            "the new review inherited the old one's added"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reviewing a napplet keeps its manifest here — the manifest only: its
    /// bytes are not fetched and nothing is installed until the user says
    /// yes. Driven through the real review fetch, from the neighborhoods.
    #[test]
    fn a_reviewed_napplet_keeps_its_manifest_and_nothing_else() {
        use myco_napplet_runtime::testing::NappletBuilder;
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("review-keeps-manifest");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        // Offline only: the neighborhoods are the one source, no public relays.
        rt.dispatch(NativeAppAction::SetOfflineOnly { enabled: true });
        let content = rt.content.clone().unwrap();

        let napplet = NappletBuilder::new().d_tag(Some("game")).build();
        let mocks = tokio::runtime::Runtime::new().unwrap();
        content.set_extension_source(
            crate::neighbor::extensions::NAPPLET_UPDATES,
            Arc::new(Holding(vec![napplet.manifest.clone()])),
        );

        let pointer = format!("{}:game", napplet.author.to_bech32().unwrap());
        rt.dispatch(NativeAppAction::FetchNapplet {
            pointer: pointer.clone(),
        });
        let mut review = None;
        for _ in 0..250 {
            let now = rt.napplet_review.lock().unwrap().clone();
            if now.as_ref().is_some_and(|r| !r.loading) {
                review = now;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let review = review.expect("the review never finished");
        assert!(review.error.is_empty(), "review failed: {}", review.error);

        let kept = || {
            mocks
                .block_on(nsite_deck::seams::newest_in_slot(
                    content.relay().as_ref(),
                    myco_napplet_runtime::KIND_NAMED,
                    &napplet.author,
                    Some("game"),
                ))
                .unwrap()
        };
        let mut held = kept();
        for _ in 0..100 {
            if held.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            held = kept();
        }
        assert_eq!(held.map(|e| e.id), Some(napplet.manifest.id));
        for (hash, _) in &napplet.blobs {
            assert!(
                !mocks.block_on(content.blobs().has(hash)),
                "review fetched the napplet's bytes"
            );
        }
        // The seeded default napplets are there; this one is not.
        let npub = napplet.author.to_bech32().unwrap();
        assert!(
            !content
                .library_snapshot()
                .iter()
                .any(|i| i.author_npub == npub),
            "review installed it"
        );
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed download still turns the sheet into the error screen, never
    /// "added"; and an outcome for a sheet the user already closed stays out.
    #[test]
    fn a_failed_install_shows_the_error_and_a_closed_sheet_stays_closed() {
        let slot = std::sync::Mutex::new(Some(crate::napplet::NappletReview {
            installing: true,
            ..review_for("naddr1a", false)
        }));
        assert!(settle_napplet_install(
            &slot,
            review_for("naddr1a", false),
            Err("no source had this napplet".to_string())
        ));
        let failed = slot.lock().unwrap().clone().unwrap();
        assert_eq!(failed.error, "no source had this napplet");
        assert!(!failed.added && !failed.installing);

        *slot.lock().unwrap() = None;
        assert!(!settle_napplet_install(
            &slot,
            review_for("naddr1a", false),
            Ok(())
        ));
        assert!(slot.lock().unwrap().is_none());
    }

    fn review_for(pointer: &str, loading: bool) -> crate::napplet::NappletReview {
        crate::napplet::NappletReview {
            pointer: pointer.to_string(),
            loading,
            installing: false,
            added: false,
            installed: false,
            ready: false,
            unreviewed: Vec::new(),
            update_available: false,
            already_installed: false,
            title: String::new(),
            description: String::new(),
            requires: Vec::new(),
            optional: Vec::new(),
            unsupported: Vec::new(),
            icon: None,
            grants: Vec::new(),
            error: String::new(),
            intent_token: String::new(),
            manifest: None,
        }
    }

    /// A fetch that finishes after the user dismissed its sheet, or asked for
    /// another napplet, must not put its result in front of them.
    #[test]
    fn a_stale_fetch_does_not_reopen_the_review() {
        // Dismissed: the slot is empty; the late result stays out of it.
        let slot = std::sync::Mutex::new(None);
        assert!(!settle_napplet_review(&slot, review_for("naddr1a", false)));
        assert!(
            slot.lock().unwrap().is_none(),
            "a dismissed sheet stays dismissed"
        );

        // Moved on: the slot belongs to B now; A's result must not replace it.
        *slot.lock().unwrap() = Some(review_for("naddr1b", true));
        assert!(!settle_napplet_review(&slot, review_for("naddr1a", false)));
        let current = slot.lock().unwrap().clone().unwrap();
        assert_eq!(current.pointer, "naddr1b");
        assert!(
            current.loading,
            "B's own fetch is still the one on the sheet"
        );

        // Still ours: the result lands and the sheet stops loading.
        let mut done = review_for("naddr1b", false);
        done.title = "B".to_string();
        assert!(settle_napplet_review(&slot, done));
        let current = slot.lock().unwrap().clone().unwrap();
        assert_eq!(
            (current.pointer.as_str(), current.title.as_str()),
            ("naddr1b", "B")
        );
        assert!(!current.loading);
    }

    /// A source holding fixed manifests and no blobs: what the neighborhoods
    /// look like to the code under test.
    struct Holding(Vec<nostr::Event>);

    #[async_trait::async_trait]
    impl nsite_deck::seams::PeerSource for Holding {
        async fn fetch_manifest(
            &self,
            author: &nostr::PublicKey,
            d_tag: Option<&str>,
        ) -> anyhow::Result<Option<nostr::Event>> {
            Ok(self
                .0
                .iter()
                .find(|e| e.pubkey == *author && e.tags.identifier() == d_tag)
                .cloned())
        }

        async fn fetch_blob(
            &self,
            _sha256_hex: &str,
            _servers: &[String],
        ) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    /// A peer source holding one napplet, files and all: a phone in reach.
    struct InReach(myco_napplet_runtime::testing::TestNapplet);

    #[async_trait::async_trait]
    impl nsite_deck::seams::PeerSource for InReach {
        async fn fetch_manifest(
            &self,
            author: &nostr::PublicKey,
            d_tag: Option<&str>,
        ) -> anyhow::Result<Option<nostr::Event>> {
            let m = &self.0.manifest;
            Ok((m.pubkey == *author && m.tags.identifier() == d_tag).then(|| m.clone()))
        }

        async fn fetch_blob(
            &self,
            sha256_hex: &str,
            _servers: &[String],
        ) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self
                .0
                .blobs
                .iter()
                .find(|(h, _)| h == sha256_hex)
                .map(|(_, b)| b.clone()))
        }
    }

    /// A preinstalled napplet the first run could not fetch is fetched from a
    /// phone in reach once one has it, offline-only and with no tap; one the
    /// user installed is left to them.
    #[test]
    fn a_missing_default_napplet_is_fetched_from_a_phone_in_reach() {
        use myco_napplet_runtime::testing::NappletBuilder;
        use nostr::nips::nip19::ToBech32;

        let dir = temp_dir("default-from-reach");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = AppRuntime::new(dir.to_str().unwrap(), "0.0.1");
        rt.dispatch(NativeAppAction::SetOfflineOnly { enabled: true });
        let content = rt.content.clone().unwrap();
        let handle = rt.rt.as_ref().unwrap().handle().clone();

        let add = |napplet: &myco_napplet_runtime::testing::TestNapplet, d: &str| {
            let npub = napplet.author.to_bech32().unwrap();
            content.add_napplet_to_library(
                &npub,
                Some(d),
                Some(d),
                &myco_napplet_runtime::host::shell_host(&napplet.author.to_bytes(), Some(d)),
                crate::napplet::effective_grants(&[]),
                Vec::new(),
                &format!("{npub}:{d}"),
                0,
            );
            npub
        };
        let game = NappletBuilder::new().d_tag(Some("game")).build();
        let (game_key, npub) = (game.author, add(&game, "game"));
        content.mark_napplet_preinstalled(&npub, Some("game"), &[]);
        let own = NappletBuilder::new().d_tag(Some("own")).build();
        let (own_key, own_npub) = (own.author, add(&own, "own"));
        handle.block_on(content.refresh_napplet_status());
        // Next to the real defaults the first run seeded, missing here too.
        let pointer = format!("{npub}:game");
        let missing = content.missing_preinstalled_napplets();
        assert!(missing.contains(&pointer), "{missing:?}");
        assert!(!missing.contains(&format!("{own_npub}:own")), "{missing:?}");

        let fetching = Arc::default();
        // Nobody in reach yet: still missing, and asked again later.
        handle.block_on(async { retry_missing_defaults(&content, &fetching) });
        // A phone with it comes into reach.
        content.set_extension_source(
            crate::neighbor::extensions::NAPPLET_UPDATES,
            Arc::new(InReach(game)),
        );
        let mut fetched = false;
        for _ in 0..250 {
            handle.block_on(async { retry_missing_defaults(&content, &fetching) });
            if !content.missing_preinstalled_napplets().contains(&pointer) {
                fetched = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            fetched,
            "the default was never fetched from the phone in reach"
        );
        let state = |author: &nostr::PublicKey, d: &str| {
            let host = myco_napplet_runtime::host::shell_host(&author.to_bytes(), Some(d));
            content
                .napplet_status_snapshot()
                .into_iter()
                .find(|s| s.host == host)
                .map(|s| s.state)
        };
        assert_eq!(state(&game_key, "game").as_deref(), Some("ready"));
        assert_eq!(state(&own_key, "own").as_deref(), Some("missing"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The neighborhoods are asked first, then the public relays; offline-only
    /// keeps the internet out, not the neighborhoods.
    #[test]
    fn a_napplet_is_asked_of_the_neighborhoods_then_the_internet() {
        let keys = nostr::Keys::generate();
        let addr = crate::napplet::NappletAddr {
            author: keys.public_key(),
            d_tag: Some("doodleduo".to_string()),
            relays: Vec::new(),
        };
        let neighborhoods = || -> Option<Arc<dyn nsite_deck::seams::PeerSource>> {
            Some(Arc::new(Holding(Vec::new())))
        };
        let count = |n: Option<Arc<dyn nsite_deck::seams::PeerSource>>, offline: bool| {
            napplet_sources(
                &addr,
                n,
                Arc::new(nsite_deck::testing::MemRelay::new()),
                offline,
            )
            .len()
        };
        assert_eq!(count(None, true), 0);
        assert_eq!(count(neighborhoods(), true), 1);
        assert_eq!(count(None, false), 1);
        assert_eq!(count(neighborhoods(), false), 2);
    }
}
