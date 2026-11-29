//! NAP-WEBRTC's peer connections: webrtc-rs, with NIP-100 signaling on relays.
//!
//! The runtime decides what a napplet may do (`myco_napplet_runtime::nap::webrtc`);
//! this is the carrying. One [`Session`] per `webrtc.open`, one webrtc-rs
//! peer connection per peer in it.
//!
//! Signaling is kind 25050, in the shape Kehto's paja speaks (the only other
//! implementation), so a napplet in Myco and one in a browser meet:
//!
//! - `connect` / `disconnect`: plaintext presence, `p`-tagged to the peers
//!   the scope names, `r`-tagged with `sha256(room)` for a room.
//! - `offer` / `answer`: NIP-44 to the peer, `{version: 1, signalId,
//!   channel, protocol, description: {type, sdp}}`. Myco adds `ordered` and
//!   `maxRetransmits`; absent (paja) they mean ordered and reliable. A peer
//!   whose delivery semantics differ is not connected, as the spec requires.
//! - The lower key offers; the other answers `connect` with its own.
//! - Not trickled: the offer waits for ICE gathering (at most 8 s).
//!
//! Admission (#149): a peer the napplet has not admitted is sent nothing —
//! no `connect`, no offer, no answer. An offer that arrives first is held
//! until the napplet decides.
//!
//! Energy: nothing here polls. Relay listens are pushed, peer and channel
//! state are webrtc-rs callbacks, and stats are not gathered. The one timer
//! re-announces presence, backing off from 2 s to a minute, and announces
//! nothing (signs nothing) while a peer is joined.
//!
//! Relays: the user's own (NIP-65, as the outbox holds it), the peer's inbox
//! for a direct session, and the napplet's hints; the configured relays when
//! the user has no list.
//!
//! Paths: ICE picks among the phone's own interfaces and, when this process
//! runs the mesh stack, a socket on this node's `fd…` address
//! ([`fips_socket`]). A peer with FIPS (Myco, or any runtime whose OS has a
//! mesh interface) is then reached over the mesh — BLE, Wi-Fi Aware, USB,
//! several hops — with no internet; a peer without it ignores the candidate.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use bytes::BytesMut;
use myco_napplet_runtime::nap::neighbor::NeighborHost;
use myco_napplet_runtime::nap::webrtc::{
    IdentityMode, LinkEvent, LinkEvents, OpenSpec, Opened, Payload, Scope, WebrtcLink,
    WebrtcTransport, IDENTITY_UNAVAILABLE, PEER_UNAVAILABLE, SIGNALING_UNAVAILABLE,
};
use myco_napplet_runtime::{CvmListen, CvmRelays, Direction, OutboxResolver, RelayLane, Signer};
use nostr::nips::nip44;
use nostr::{Event, EventBuilder, EventId, Filter, Keys, Kind, PublicKey, Tag, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription,
};

/// NIP-100's signaling kind.
pub(crate) const KIND_SIGNAL: u16 = 25050;
/// A signal older (or newer) than this is ignored.
const SIGNAL_MAX_AGE: u64 = 5 * 60;
/// How long an offer or answer waits for ICE gathering.
///
/// Short on purpose: host and mesh candidates are there at once, and a STUN
/// server that answers at all answers within a second. A STUN request that
/// never returns (offline, or through the mesh socket) must not hold the
/// offer back, and a signer app's prompt comes after this.
const GATHER_TIMEOUT: Duration = Duration::from_secs(2);

/// The same cap for a game in a neighborhood: its peers are reached on the
/// mesh or the local network, never through an address a STUN server would
/// report, so the description goes out once the host candidates are in.
/// Waiting for STUN there only held the join back, by the whole cap when
/// the phone was offline.
const NEIGHBORHOOD_GATHER_TIMEOUT: Duration = Duration::from_millis(300);

/// How long ICE waits before nominating a host pair, so that the mesh path,
/// which can answer later than the local network (over BLE, ~160 ms), still
/// wins on priority. When another path is the only one that works, it is
/// taken after this.
const HOST_ACCEPTANCE_WAIT: Duration = Duration::from_millis(500);

/// Label of the diagnostic channel between two Myco runtimes; see [`ping`].
const PING_CHANNEL: &str = "myco-ping";

/// A round trip between the two runtimes, below the napplet: the answering
/// side pings four times a second, the other echoes, and the pinger logs the
/// average and worst every 5 s. Shows how much of a napplet's round trip is
/// the connection itself. Diagnostic; ends with the channel.
mod ping {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use webrtc::data_channel::{DataChannel, DataChannelEvent};

    const EVERY: Duration = Duration::from_millis(250);
    const REPORT: Duration = Duration::from_secs(5);

    pub(super) async fn run(dc: Arc<dyn DataChannel>, pinger: bool) {
        let mut open = false;
        let mut next = 0u64;
        let mut sent: VecDeque<(u64, Instant)> = VecDeque::new();
        let (mut n, mut total, mut worst) = (0u32, Duration::ZERO, Duration::ZERO);
        let mut since = Instant::now();
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                event = dc.poll() => match event {
                    Some(DataChannelEvent::OnOpen) => open = true,
                    Some(DataChannelEvent::OnMessage(m)) => {
                        let text = String::from_utf8_lossy(&m.data);
                        if let Some(id) = text.strip_prefix("ping ") {
                            let _ = dc.send_text(&format!("pong {id}")).await;
                        } else if let Some(id) = text.strip_prefix("pong ").and_then(|i| i.parse::<u64>().ok()) {
                            while let Some((sent_id, at)) = sent.pop_front() {
                                if sent_id == id {
                                    let rtt = at.elapsed();
                                    n += 1;
                                    total += rtt;
                                    worst = worst.max(rtt);
                                    break;
                                }
                            }
                        }
                    }
                    Some(DataChannelEvent::OnClose) | None => return,
                    Some(_) => {}
                },
                _ = tick.tick(), if pinger && open => {
                    if sent.len() >= 16 {
                        sent.pop_front();
                    }
                    sent.push_back((next, Instant::now()));
                    if dc.send_text(&format!("ping {next}")).await.is_err() {
                        return;
                    }
                    next += 1;
                    if since.elapsed() >= REPORT && n > 0 {
                        tracing::info!(
                            avg_ms = format!("{:.1}", total.as_secs_f64() * 1000.0 / f64::from(n)),
                            max_ms = format!("{:.1}", worst.as_secs_f64() * 1000.0),
                            n,
                            "webrtc: runtime ping"
                        );
                        (n, total, worst) = (0, Duration::ZERO, Duration::ZERO);
                        since = Instant::now();
                    }
                }
            }
        }
    }
}

/// A description's candidates as `address:port type`, for the log.
fn candidate_lines(sdp: &str) -> String {
    let list: Vec<String> = sdp
        .lines()
        .filter_map(|l| l.strip_prefix("a=candidate:"))
        .map(|c| {
            let f: Vec<&str> = c.split(' ').collect();
            format!(
                "{}:{} {}",
                f.get(4).unwrap_or(&"?"),
                f.get(5).unwrap_or(&"?"),
                f.get(7).unwrap_or(&"?")
            )
        })
        .collect();
    if list.is_empty() {
        "none".into()
    } else {
        list.join(", ")
    }
}

/// A host candidate's priority that is not the mesh's: half the local
/// preference. Below the mesh candidate, which keeps the full one, and still
/// above every reflexive and relayed candidate (their type preference is
/// lower).
fn other_host_priority(component: u32) -> u32 {
    (126 << 24) | (32767 << 8) | (256 - component.min(256))
}

/// `sdp` as it goes to the peer: each candidate once, none on an
/// unspecified address, and the mesh first.
///
/// - A socket bound to `[::]:0` is offered as `:: <port>`, an address
///   nobody can send to; it is left out.
/// - The same candidate can appear twice; the second is left out.
/// - Every non-mesh host candidate goes out with [`other_host_priority`],
///   while a mesh (`fd…`) candidate keeps the top one. The far side ranks
///   pairs by the priorities we send, so between two paths that both work it
///   picks the mesh: FIPS carries the connection whenever it can.
pub(crate) fn shape_candidates(sdp: &str) -> String {
    let mut out = String::with_capacity(sdp.len());
    let mut seen = std::collections::HashSet::new();
    for line in sdp.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let end = &line[body.len()..];
        let Some(value) = body.strip_prefix("a=candidate:") else {
            out.push_str(line);
            continue;
        };
        let fields: Vec<&str> = value.split(' ').collect();
        let (Some(component), Some(transport), Some(address), Some(port), Some(kind)) = (
            fields.get(1),
            fields.get(2),
            fields.get(4),
            fields.get(5),
            fields.get(7),
        ) else {
            out.push_str(line);
            continue;
        };
        let ip = address.parse::<std::net::IpAddr>().ok();
        if ip.is_some_and(|ip| ip.is_unspecified()) {
            continue;
        }
        let key = format!(
            "{component} {} {address} {port} {kind}",
            transport.to_ascii_lowercase()
        );
        if !seen.insert(key) {
            continue;
        }
        let mesh =
            matches!(ip, Some(std::net::IpAddr::V6(v6)) if fips_host::netstack::is_mesh(&v6));
        let component: u32 = component.parse().unwrap_or(1);
        out.push_str("a=candidate:");
        if *kind == "host" && !mesh {
            let priority = other_host_priority(component).to_string();
            let mut fixed = fields.clone();
            fixed[3] = &priority;
            out.push_str(&fixed.join(" "));
        } else {
            out.push_str(value);
        }
        out.push_str(end);
    }
    out
}

/// How long a publish may wait for a relay's `OK`.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);
/// Presence re-announcing: first gap, and the longest.
const ANNOUNCE_FIRST: Duration = Duration::from_secs(2);
const ANNOUNCE_MAX: Duration = Duration::from_secs(60);
/// Peers one session connects at once (as the runtime's limit).
const MAX_PEERS: usize = 8;
/// Payloads queued to one peer before `send` says the peer is unavailable.
const SEND_QUEUE: usize = 256;
/// Signals remembered as seen, per session.
const SEEN_MEMORY: usize = 512;
/// The relays a session signals on, at most.
const MAX_RELAYS: usize = 12;

/// The STUN server used when nothing else is configured. It learns this
/// phone's public address when a session opens, nothing more.
pub(crate) const DEFAULT_STUN: &[&str] = &["stun:stun.cloudflare.com:3478"];

mod fips_socket;

/// The mesh stack to put a FIPS socket on, when there is one.
pub(crate) type MeshStack = Arc<dyn Fn() -> Option<fips_host::netstack::Netstack> + Send + Sync>;

/// The device's WebRTC: shared by every window.
pub(crate) struct CoreWebrtc {
    relays: Arc<dyn CvmRelays>,
    signer: Arc<dyn Signer>,
    /// The user's relays, and the peer's. `None` in tests.
    resolver: Option<Arc<dyn OutboxResolver>>,
    /// Signaling relays when no plan has any.
    fallback: Vec<String>,
    ice_servers: Vec<String>,
    /// Where peer connections bind: every interface, or loopback in tests.
    udp_addrs: Vec<String>,
    mesh: MeshStack,
    /// The device's neighborhoods, for `signaling.neighborhood`.
    neighbors: Option<Arc<dyn NeighborHost>>,
}

impl CoreWebrtc {
    pub(crate) fn new(
        relays: Arc<dyn CvmRelays>,
        signer: Arc<dyn Signer>,
        resolver: Option<Arc<dyn OutboxResolver>>,
        fallback: Vec<String>,
        ice_servers: Vec<String>,
    ) -> Self {
        Self {
            relays,
            signer,
            resolver,
            fallback,
            ice_servers,
            udp_addrs: vec!["0.0.0.0:0".into(), "[::]:0".into()],
            mesh: Arc::new(|| None),
            neighbors: None,
        }
    }

    /// Signal inside neighborhoods when a napplet names one.
    pub(crate) fn with_neighbors(mut self, neighbors: Arc<dyn NeighborHost>) -> Self {
        self.neighbors = Some(neighbors);
        self
    }

    /// Offer a FIPS candidate on whatever mesh stack `mesh` returns.
    pub(crate) fn with_mesh(mut self, mesh: MeshStack) -> Self {
        self.mesh = mesh;
        self
    }

    /// Bind peer connections here instead of every interface.
    #[cfg(test)]
    pub(crate) fn bound_to(mut self, addrs: &[&str]) -> Self {
        self.udp_addrs = addrs.iter().map(|a| a.to_string()).collect();
        self
    }

    /// Where to signal when the user has no relay list: Myco's configured
    /// relays (a plan naming nobody), else the fixed fallback.
    async fn policy_relays(&self) -> Vec<String> {
        let planned = self.plan(Direction::Publish, &[]).await;
        if planned.is_empty() {
            self.fallback.clone()
        } else {
            planned
        }
    }

    /// Internet relays a plan for `authors` names.
    async fn plan(&self, direction: Direction, authors: &[PublicKey]) -> Vec<String> {
        let Some(resolver) = &self.resolver else {
            return Vec::new();
        };
        resolver
            .plan_stored(direction, authors, &[])
            .await
            .lanes
            .into_iter()
            .filter_map(|lane| match lane {
                RelayLane::Internet { url } => Some(url),
                _ => None,
            })
            .collect()
    }
}

fn push_unique(out: &mut Vec<String>, urls: impl IntoIterator<Item = String>) {
    for url in urls {
        if out.len() >= MAX_RELAYS {
            return;
        }
        if !out.contains(&url) {
            out.push(url);
        }
    }
}

/// Who signs this session's signaling.
enum SigKey {
    User(Arc<dyn Signer>),
    Own(Keys),
}

impl SigKey {
    async fn sign(&self, builder: EventBuilder, me: PublicKey) -> anyhow::Result<Event> {
        match self {
            SigKey::User(signer) => signer.sign(builder.build(me)).await,
            SigKey::Own(keys) => Ok(builder.sign_with_keys(keys)?),
        }
    }

    async fn encrypt(&self, peer: &PublicKey, plain: &str) -> anyhow::Result<String> {
        match self {
            SigKey::User(signer) => signer.nip44_encrypt(peer, plain).await,
            SigKey::Own(keys) => Ok(nip44::encrypt(
                keys.secret_key(),
                peer,
                plain,
                nip44::Version::V2,
            )?),
        }
    }

    async fn decrypt(&self, peer: &PublicKey, cipher: &str) -> anyhow::Result<String> {
        match self {
            SigKey::User(signer) => signer.nip44_decrypt(peer, cipher).await,
            SigKey::Own(keys) => Ok(nip44::decrypt(keys.secret_key(), peer, cipher)?),
        }
    }
}

/// An offer or answer, as encrypted to the peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalPayload {
    version: u8,
    signal_id: String,
    channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protocol: Option<String>,
    description: Description,
    /// Myco's: the delivery semantics. Absent means ordered and reliable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ordered: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_retransmits: Option<u32>,
    /// Myco's, diagnostic: on an offer, "I'm Myco: open a `myco-ping`
    /// channel and I'll answer it". Another runtime never sets it, so it
    /// never sees that channel.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    myco_ping: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Description {
    #[serde(rename = "type")]
    kind: String,
    sdp: String,
}

#[async_trait]
impl WebrtcTransport for CoreWebrtc {
    async fn open(&self, spec: OpenSpec, events: LinkEvents) -> Result<Opened, &'static str> {
        // Where later work runs, whatever thread asks for it.
        let rt = tokio::runtime::Handle::try_current().map_err(|_| SIGNALING_UNAVAILABLE)?;
        // A neighborhood signals only inside it, never on relays.
        let neighborhood = match (&spec.signaling.neighborhood, &self.neighbors) {
            (Some(address), Some(host)) => Some((host.clone(), address.clone())),
            (Some(_), None) => return Err(SIGNALING_UNAVAILABLE),
            (None, _) => None,
        };
        if neighborhood.is_none() && !self.relays.available() {
            return Err(SIGNALING_UNAVAILABLE);
        }
        let user = self.signer.public_key().await.ok();
        let (key, me, identity) = match (spec.identity, user) {
            (Some(IdentityMode::Ephemeral), _) | (None, None) => {
                let keys = Keys::generate();
                let me = keys.public_key();
                (SigKey::Own(keys), me, IdentityMode::Ephemeral)
            }
            (Some(IdentityMode::Account), None) => return Err(IDENTITY_UNAVAILABLE),
            (_, Some(me)) => (SigKey::User(self.signer.clone()), me, IdentityMode::Account),
        };

        // Where to listen and where to publish.
        let mut listen = spec.signaling.relays.clone();
        let mut publish = spec.signaling.relays.clone();
        if neighborhood.is_some() {
            listen.clear();
            publish.clear();
        } else if identity == IdentityMode::Account {
            // Signals for me land on my inbox; a room's go where its members
            // publish, which for people sharing relays is their outbox too.
            push_unique(&mut listen, self.plan(Direction::Write, &[me]).await);
            push_unique(&mut listen, self.plan(Direction::Read, &[me]).await);
            push_unique(&mut publish, self.plan(Direction::Publish, &[me]).await);
        }
        if neighborhood.is_none() && (listen.is_empty() || publish.is_empty()) {
            let fallback = self.policy_relays().await;
            push_unique(&mut listen, fallback.clone());
            push_unique(&mut publish, fallback);
        }
        if neighborhood.is_none() && listen.is_empty() {
            return Err(SIGNALING_UNAVAILABLE);
        }
        // Peers' inboxes, for the `p`-tagged signals to them.
        let named: Vec<PublicKey> = match &spec.scope {
            Scope::Direct { pubkey } => PublicKey::from_hex(pubkey).ok().into_iter().collect(),
            Scope::Room {
                peers: Some(peers), ..
            } => peers
                .iter()
                .filter_map(|p| PublicKey::from_hex(p).ok())
                .collect(),
            Scope::Room { peers: None, .. } => Vec::new(),
        };
        if !named.is_empty() && neighborhood.is_none() {
            push_unique(&mut publish, self.plan(Direction::Write, &named).await);
        }

        let room_hash = match &spec.scope {
            Scope::Room { room, .. } => Some(hex::encode(Sha256::digest(room.as_bytes()))),
            Scope::Direct { .. } => None,
        };
        let ordered = spec.ordered;
        let max_retransmits = spec.max_retransmits.map(|n| n.min(u16::MAX as u32));
        let mut signaling = spec.signaling.clone();
        signaling.relays = publish.clone();

        let route = match &neighborhood {
            Some((host, address)) => Route::Neighborhood {
                host: host.clone(),
                address: address.clone(),
            },
            None => Route::Relays(publish),
        };
        let session = Arc::new(Session {
            me,
            key,
            room_hash,
            named,
            spec,
            route,
            relays: self.relays.clone(),
            ice_servers: self.ice_servers.clone(),
            udp_addrs: self.udp_addrs.clone(),
            mesh: self.mesh.clone(),
            events,
            closed: AtomicBool::new(false),
            state: Mutex::new(State::default()),
            stop: watch::channel(false).0,
            opened: std::time::Instant::now(),
            rt,
        });

        let filter = match &session.room_hash {
            Some(hash) => Filter::new()
                .kind(Kind::Custom(KIND_SIGNAL))
                .custom_tag(nostr::SingleLetterTag::lowercase(nostr::Alphabet::R), hash)
                .since(Timestamp::now() - 60),
            None => Filter::new()
                .kind(Kind::Custom(KIND_SIGNAL))
                .pubkey(me)
                .since(Timestamp::now() - 60),
        };
        let weak = Arc::downgrade(&session);
        let deliver: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(move |event| {
            if let Some(session) = weak.upgrade() {
                tokio::spawn(async move { session.on_signal(event).await });
            }
        });
        // Listen before announcing: an answer to our `connect` must not miss us.
        match neighborhood {
            Some((host, address)) => {
                let feed = host
                    .subscribe(&session.spec.napplet, &address, vec![filter])
                    .await
                    .map_err(|_| SIGNALING_UNAVAILABLE)?;
                // Signals are never held, so the backlog is empty; what
                // matters is what arrives, until the session closes.
                let mut live = feed.live;
                let mut stop = session.stop.subscribe();
                tokio::spawn(async move {
                    use futures_util::StreamExt as _;
                    loop {
                        tokio::select! {
                            next = live.next() => match next {
                                Some(event) => deliver(event),
                                None => return,
                            },
                            _ = stop.changed() => return,
                        }
                    }
                });
            }
            None => {
                let held = self.relays.listen(&listen, vec![filter], deliver).await;
                session
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .listen = Some(held);
            }
        }
        session.clone().start_announcing();

        Ok(Opened {
            link: Box::new(SessionLink(session)),
            ordered,
            max_retransmits,
            signaling,
            identity: Some(identity),
        })
    }
}

/// Where a session's signals travel.
enum Route {
    /// These relays.
    Relays(Vec<String>),
    /// Only this napplet's neighborhood address, never a relay.
    Neighborhood {
        host: Arc<dyn NeighborHost>,
        address: String,
    },
}

/// One peer in a session.
struct Peer {
    /// This connection's id: callbacks from an older or duplicate connection
    /// to the same peer must not touch this one.
    conn: u64,
    pc: Arc<dyn PeerConnection>,
    signal_id: String,
    joined: bool,
    /// Payloads to this peer, in order. `None` until its channel exists.
    tx: Option<mpsc::Sender<Payload>>,
}

#[derive(Default)]
struct State {
    peers: HashMap<PublicKey, Peer>,
    /// Peers a connection is being made to: reserved before any await, so
    /// two signals for one peer make one connection.
    connecting: HashSet<PublicKey>,
    next_conn: u64,
    admitted: HashSet<PublicKey>,
    requested: HashSet<PublicKey>,
    /// Offers from peers not admitted yet.
    held_offers: HashMap<PublicKey, SignalPayload>,
    /// Peers whose `connect` was answered with ours.
    acked: HashSet<PublicKey>,
    seen: VecDeque<EventId>,
    listen: Option<CvmListen>,
}

struct Session {
    me: PublicKey,
    key: SigKey,
    spec: OpenSpec,
    room_hash: Option<String>,
    /// Keys the scope names (direct, or a room's `peers`).
    named: Vec<PublicKey>,
    route: Route,
    relays: Arc<dyn CvmRelays>,
    ice_servers: Vec<String>,
    udp_addrs: Vec<String>,
    mesh: MeshStack,
    events: LinkEvents,
    closed: AtomicBool,
    state: Mutex<State>,
    /// Flipped once, when the session closes: stops the announcer.
    stop: watch::Sender<bool>,
    /// When the session was opened: how long joining took, for the log.
    opened: std::time::Instant,
    /// The runtime the session was opened on. The window calls `admit` and
    /// `close` from its own thread, outside any runtime (closing a window
    /// runs on Kotlin's main thread), so work they start goes here.
    rt: tokio::runtime::Handle,
}

impl Session {
    fn emit(&self, event: LinkEvent) {
        if !self.closed.load(Ordering::SeqCst) {
            (self.events)(event);
        }
    }

    fn allows(&self, peer: &PublicKey) -> bool {
        *peer != self.me && self.spec.scope.allows(&peer.to_hex())
    }

    fn needs_admission(&self, peer: &PublicKey) -> bool {
        self.spec.napplet_admits
            && !self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .admitted
                .contains(peer)
    }

    /// Presence, re-announced with back-off until a direct session's peer
    /// has joined or the session closes.
    fn start_announcing(self: Arc<Self>) {
        let weak = Arc::downgrade(&self);
        let mut stop = self.stop.subscribe();
        drop(self);
        tokio::spawn(async move {
            let mut gap = ANNOUNCE_FIRST;
            loop {
                {
                    let Some(session) = weak.upgrade() else {
                        return;
                    };
                    if session.closed.load(Ordering::SeqCst) {
                        return;
                    }
                    let joined = session
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .peers
                        .values()
                        .any(|p| p.joined);
                    if joined {
                        // Someone is here: nothing to announce, and nothing
                        // to sign. Looked at again once a minute, so a
                        // session whose peers all left announces again.
                        gap = ANNOUNCE_MAX;
                    } else {
                        session.publish_presence("connect", None).await;
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(gap) => {}
                    _ = stop.changed() => return,
                }
                gap = (gap * 2).min(ANNOUNCE_MAX);
            }
        });
    }

    fn base_tags(&self, kind: &str) -> Vec<Tag> {
        let mut tags = vec![Tag::custom(nostr::TagKind::custom("type"), [kind])];
        if let Some(hash) = &self.room_hash {
            tags.push(Tag::custom(
                nostr::TagKind::SingleLetter(nostr::SingleLetterTag::lowercase(nostr::Alphabet::R)),
                [hash.as_str()],
            ));
        }
        tags
    }

    async fn publish_presence(&self, kind: &str, to: Option<PublicKey>) {
        let mut tags = self.base_tags(kind);
        match to {
            Some(peer) => tags.push(Tag::public_key(peer)),
            None => tags.extend(self.named.iter().map(|p| Tag::public_key(*p))),
        }
        self.publish(tags, String::new()).await;
    }

    async fn publish(&self, tags: Vec<Tag>, content: String) {
        let what = tags
            .first()
            .and_then(|t| t.content())
            .unwrap_or_default()
            .to_string();
        let started = std::time::Instant::now();
        let builder = EventBuilder::new(Kind::Custom(KIND_SIGNAL), content).tags(tags);
        let Ok(event) = self.key.sign(builder, self.me).await else {
            tracing::debug!("webrtc: signaling not signed");
            return;
        };
        match &self.route {
            Route::Relays(relays) => {
                let ok = self.relays.publish(relays, &event, PUBLISH_TIMEOUT).await;
                tracing::info!(signal = %what, ok, ms = started.elapsed().as_millis() as u64, "webrtc: signal sent to relays");
            }
            Route::Neighborhood { host, address } => {
                let result = host.publish(&self.spec.napplet, address, event).await;
                tracing::info!(
                    signal = %what,
                    error = result.as_ref().err().map(|e| e.as_str()).unwrap_or(""),
                    ms = started.elapsed().as_millis() as u64,
                    "webrtc: signal sent to the neighborhood"
                );
            }
        }
    }

    /// One signal from the relays.
    async fn on_signal(self: Arc<Self>, event: Event) {
        if self.closed.load(Ordering::SeqCst)
            || event.kind != Kind::Custom(KIND_SIGNAL)
            || event.pubkey == self.me
            || event.verify().is_err()
        {
            return;
        }
        let now = Timestamp::now().as_secs();
        if now.abs_diff(event.created_at.as_secs()) > SIGNAL_MAX_AGE {
            tracing::info!(
                age_s = now.abs_diff(event.created_at.as_secs()),
                "webrtc: signal dropped: too old or from the future"
            );
            return;
        }
        let tag = |name: &str| -> Vec<String> {
            event
                .tags
                .iter()
                .filter(|t| t.kind().as_str() == name)
                .filter_map(|t| t.content().map(str::to_string))
                .collect()
        };
        if let Some(hash) = &self.room_hash {
            if tag("r").first() != Some(hash) {
                return;
            }
        }
        let recipients = tag("p");
        if !recipients.is_empty() && !recipients.contains(&self.me.to_hex()) {
            return;
        }
        let peer = event.pubkey;
        let what = tag("type").first().cloned().unwrap_or_default();
        if !self.allows(&peer) {
            tracing::info!(signal = %what, "webrtc: signal dropped: peer not allowed");
            return;
        }
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.seen.contains(&event.id) {
                return;
            }
            tracing::info!(signal = %what, "webrtc: signal received");
            if state.seen.len() >= SEEN_MEMORY {
                state.seen.pop_front();
            }
            state.seen.push_back(event.id);
        }
        match tag("type").first().map(String::as_str) {
            Some("connect") => self.on_connect(peer).await,
            Some("disconnect") => self.drop_peer(&peer, None, false).await,
            Some(kind @ ("offer" | "answer")) => {
                let Ok(plain) = self.key.decrypt(&peer, &event.content).await else {
                    return;
                };
                let Ok(payload) = serde_json::from_str::<SignalPayload>(&plain) else {
                    return;
                };
                if !self.matches(&payload) || payload.description.kind != kind {
                    tracing::info!(
                        signal = kind,
                        "webrtc: signal dropped: other channel or semantics"
                    );
                    return;
                }
                tracing::debug!(
                    signal = kind,
                    candidates = %candidate_lines(&payload.description.sdp),
                    "webrtc: description received"
                );
                if kind == "offer" {
                    self.on_offer(peer, payload).await;
                } else {
                    self.on_answer(peer, payload).await;
                }
            }
            _ => {}
        }
    }

    /// Same channel, protocol and delivery semantics, or not a peer of ours.
    fn matches(&self, p: &SignalPayload) -> bool {
        p.version == 1
            && p.channel == self.spec.channel
            && p.protocol == self.spec.protocol
            && p.ordered.unwrap_or(true) == self.spec.ordered
            && p.max_retransmits == self.spec.max_retransmits
    }

    /// Ask the napplet, once, before anything reaches `peer`. True when it
    /// still has to answer.
    fn hold_for_admission(&self, peer: &PublicKey) -> bool {
        if !self.needs_admission(peer) {
            return false;
        }
        let first = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requested
            .insert(*peer);
        if first {
            self.emit(LinkEvent::Request {
                pubkey: peer.to_hex(),
                identity: None,
            });
        }
        true
    }

    async fn on_connect(self: Arc<Self>, peer: PublicKey) {
        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.peers.contains_key(&peer)
                || state.connecting.contains(&peer)
                || state.peers.len() >= MAX_PEERS
            {
                tracing::info!(
                    known = state.peers.contains_key(&peer),
                    connecting = state.connecting.contains(&peer),
                    "webrtc: connect ignored: already connected or connecting"
                );
                return;
            }
        }
        if self.hold_for_admission(&peer) {
            return;
        }
        self.reach(peer).await;
    }

    /// Start towards an admitted peer: offer if ours is the lower key, else
    /// say we are here so they offer.
    async fn reach(self: Arc<Self>, peer: PublicKey) {
        if self.me.to_hex() < peer.to_hex() {
            self.offer(peer).await;
        } else {
            let first = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .acked
                .insert(peer);
            if first {
                self.publish_presence("connect", Some(peer)).await;
            }
        }
    }

    fn channel_init(&self) -> RTCDataChannelInit {
        RTCDataChannelInit {
            ordered: self.spec.ordered,
            max_retransmits: self
                .spec
                .max_retransmits
                .map(|n| n.min(u16::MAX as u32) as u16),
            protocol: self.spec.protocol.clone().unwrap_or_default(),
            ..Default::default()
        }
    }

    /// Reserve `peer` for a new connection: `None` if one exists or is
    /// being made, or the session is full or closed.
    fn reserve(&self, peer: PublicKey) -> Option<u64> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed.load(Ordering::SeqCst)
            || state.peers.contains_key(&peer)
            || state.connecting.contains(&peer)
            || state.peers.len() + state.connecting.len() >= MAX_PEERS
        {
            return None;
        }
        state.connecting.insert(peer);
        state.next_conn += 1;
        Some(state.next_conn)
    }

    /// Turn a reservation into a peer, or give it back (`pc` is closed).
    fn settle(
        &self,
        peer: PublicKey,
        conn: u64,
        made: Option<(Arc<dyn PeerConnection>, String)>,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.connecting.remove(&peer);
        let Some((pc, signal_id)) = made else {
            return false;
        };
        if self.closed.load(Ordering::SeqCst) {
            drop(state);
            tokio::spawn(async move {
                let _ = pc.close().await;
            });
            return false;
        }
        state.peers.insert(
            peer,
            Peer {
                conn,
                pc,
                signal_id,
                joined: false,
                tx: None,
            },
        );
        true
    }

    async fn new_pc(
        self: &Arc<Self>,
        peer: PublicKey,
        conn: u64,
    ) -> Option<(Arc<dyn PeerConnection>, watch::Receiver<bool>)> {
        let (gathered_tx, gathered_rx) = watch::channel(false);
        let handler = Arc::new(PeerHandler {
            session: Arc::downgrade(self),
            peer,
            conn,
            gathered: gathered_tx,
        });
        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(if self.ice_servers.is_empty() {
                Vec::new()
            } else {
                vec![RTCIceServer {
                    urls: self.ice_servers.clone(),
                    ..Default::default()
                }]
            })
            .build();
        // Give a faster direct path a moment to answer too: otherwise the
        // first pair to answer is nominated, whatever its priority.
        let settings = webrtc::peer_connection::SettingEngineBuilder::new()
            .with_host_acceptance_min_wait(Some(HOST_ACCEPTANCE_WAIT))
            .build();
        let pc = PeerConnectionBuilder::new()
            .with_configuration(config)
            .with_setting_engine(settings)
            .with_handler(handler)
            .with_udp_addrs(self.udp_addrs.clone())
            .with_udp_sockets(self.fips_socket())
            .build()
            .await;
        let pc = match pc {
            Ok(pc) => pc,
            Err(e) => {
                tracing::warn!("webrtc: peer connection not made: {e}");
                return None;
            }
        };
        Some((Arc::new(pc), gathered_rx))
    }

    /// A FIPS socket for one peer connection, if this process runs the mesh
    /// stack. Freed with the connection.
    fn fips_socket(&self) -> Vec<Arc<dyn webrtc::runtime::AsyncUdpSocket>> {
        let Some(stack) = (self.mesh)() else {
            return Vec::new();
        };
        match stack.bind_udp(0) {
            Ok(socket) => vec![Arc::new(fips_socket::FipsUdp(socket))],
            Err(e) => {
                tracing::debug!("webrtc: no mesh socket: {e}");
                Vec::new()
            }
        }
    }

    /// Wait for ICE gathering, bounded: non-trickle signaling sends the
    /// whole description once.
    async fn gathered(&self, mut rx: watch::Receiver<bool>) {
        let cap = match self.route {
            Route::Neighborhood { .. } => NEIGHBORHOOD_GATHER_TIMEOUT,
            Route::Relays(_) => GATHER_TIMEOUT,
        };
        let _ = tokio::time::timeout(cap, rx.wait_for(|done| *done)).await;
    }

    async fn send_description(
        &self,
        peer: PublicKey,
        signal_id: &str,
        desc: RTCSessionDescription,
    ) {
        let kind = desc.sdp_type.to_string();
        tracing::debug!(
            signal = %kind,
            candidates = %candidate_lines(&desc.sdp),
            "webrtc: description sent"
        );
        let payload = SignalPayload {
            version: 1,
            signal_id: signal_id.to_string(),
            channel: self.spec.channel.clone(),
            protocol: self.spec.protocol.clone(),
            description: Description {
                kind: kind.clone(),
                sdp: shape_candidates(&desc.sdp),
            },
            ordered: (!self.spec.ordered).then_some(false),
            max_retransmits: self.spec.max_retransmits,
            myco_ping: kind == "offer",
        };
        let Ok(plain) = serde_json::to_string(&payload) else {
            return;
        };
        let Ok(content) = self.key.encrypt(&peer, &plain).await else {
            tracing::debug!("webrtc: signal not encrypted");
            return;
        };
        let mut tags = self.base_tags(&kind);
        tags.push(Tag::public_key(peer));
        self.publish(tags, content).await;
    }

    async fn offer(self: Arc<Self>, peer: PublicKey) {
        let Some(conn) = self.reserve(peer) else {
            return;
        };
        let made = self.new_pc(peer, conn).await;
        let signal_id = uuid_like();
        let Some((pc, gathered)) = made else {
            self.settle(peer, conn, None);
            return;
        };
        if !self.settle(peer, conn, Some((pc.clone(), signal_id.clone()))) {
            return;
        }
        let failed =
            |session: Arc<Self>| async move { session.drop_peer(&peer, Some(conn), true).await };
        let Ok(dc) = pc
            .create_data_channel(&self.spec.channel, Some(self.channel_init()))
            .await
        else {
            return failed(self).await;
        };
        self.attach(peer, conn, dc);
        let Ok(offer) = pc.create_offer(None).await else {
            return failed(self).await;
        };
        if pc.set_local_description(offer).await.is_err() {
            return failed(self).await;
        }
        self.gathered(gathered).await;
        if let Some(desc) = pc.local_description().await {
            self.send_description(peer, &signal_id, desc).await;
        }
    }

    async fn on_offer(self: Arc<Self>, peer: PublicKey, payload: SignalPayload) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.peers.contains_key(&peer)
                || state.connecting.contains(&peer)
                || state.peers.len() >= MAX_PEERS
            {
                tracing::info!(
                    known = state.peers.contains_key(&peer),
                    connecting = state.connecting.contains(&peer),
                    "webrtc: offer ignored: already connected or connecting"
                );
                return;
            }
            if self.spec.napplet_admits && !state.admitted.contains(&peer) {
                tracing::info!("webrtc: offer held until the napplet admits");
                state.held_offers.insert(peer, payload);
                drop(state);
                self.hold_for_admission(&peer);
                return;
            }
        }
        self.answer(peer, payload).await;
    }

    async fn answer(self: Arc<Self>, peer: PublicKey, payload: SignalPayload) {
        let Ok(offer) = RTCSessionDescription::offer(payload.description.sdp) else {
            return;
        };
        let Some(conn) = self.reserve(peer) else {
            return;
        };
        let Some((pc, gathered)) = self.new_pc(peer, conn).await else {
            self.settle(peer, conn, None);
            return;
        };
        if !self.settle(peer, conn, Some((pc.clone(), payload.signal_id.clone()))) {
            return;
        }
        let failed =
            |session: Arc<Self>| async move { session.drop_peer(&peer, Some(conn), true).await };
        if pc.set_remote_description(offer).await.is_err() {
            return failed(self).await;
        }
        let Ok(answer) = pc.create_answer(None).await else {
            return failed(self).await;
        };
        if pc.set_local_description(answer).await.is_err() {
            return failed(self).await;
        }
        // Opens once the connection is up; no renegotiation, the offer
        // already carries the data channels' transport.
        if payload.myco_ping {
            if let Ok(dc) = pc.create_data_channel(PING_CHANNEL, None).await {
                tokio::spawn(ping::run(dc, true));
            }
        }
        self.gathered(gathered).await;
        if let Some(desc) = pc.local_description().await {
            self.send_description(peer, &payload.signal_id, desc).await;
        }
    }

    async fn on_answer(self: Arc<Self>, peer: PublicKey, payload: SignalPayload) {
        let (pc, conn) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.peers.get(&peer) {
                Some(p) if p.signal_id == payload.signal_id => (p.pc.clone(), p.conn),
                _ => return,
            }
        };
        let Ok(answer) = RTCSessionDescription::answer(payload.description.sdp) else {
            return;
        };
        if pc.remote_description().await.is_some() {
            return;
        }
        if pc.set_remote_description(answer).await.is_err() {
            self.drop_peer(&peer, Some(conn), true).await;
        }
    }

    /// Run `dc` for `peer`: report it open, deliver what arrives, and feed it
    /// what the napplet sends, in order.
    fn attach(self: &Arc<Self>, peer: PublicKey, conn: u64, dc: Arc<dyn DataChannel>) {
        let (tx, mut rx) = mpsc::channel::<Payload>(SEND_QUEUE);
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.peers.get_mut(&peer) {
                Some(p) if p.conn == conn => p.tx = Some(tx),
                _ => return,
            }
        }
        let writer = dc.clone();
        tokio::spawn(async move {
            while let Some(payload) = rx.recv().await {
                let sent = match payload {
                    Payload::Text(text) => writer.send_text(&text).await,
                    Payload::Bytes(bytes) => writer.send(BytesMut::from(&bytes[..])).await,
                };
                if sent.is_err() {
                    break;
                }
            }
        });
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(event) = dc.poll().await {
                let Some(session) = weak.upgrade() else {
                    return;
                };
                match event {
                    DataChannelEvent::OnOpen => {
                        let first = {
                            let mut state = session
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            match state.peers.get_mut(&peer) {
                                Some(p) if p.conn == conn && !p.joined => {
                                    p.joined = true;
                                    true
                                }
                                _ => false,
                            }
                        };
                        if first {
                            session.emit(LinkEvent::Joined {
                                pubkey: peer.to_hex(),
                                identity: None,
                            });
                        }
                    }
                    DataChannelEvent::OnMessage(m) => {
                        let payload = if m.is_string {
                            match String::from_utf8(m.data.to_vec()) {
                                Ok(text) => Payload::Text(text),
                                Err(_) => continue,
                            }
                        } else {
                            Payload::Bytes(m.data.to_vec())
                        };
                        session.emit(LinkEvent::Received {
                            from: peer.to_hex(),
                            payload,
                        });
                    }
                    DataChannelEvent::OnClose => {
                        session.drop_peer(&peer, Some(conn), false).await;
                        return;
                    }
                    _ => {}
                }
            }
        });
    }

    /// Say once, at connect, which path ICE chose and its round trip. One
    /// stats read per connection; nothing is sampled after.
    async fn log_path(&self, peer: PublicKey, conn: u64) {
        use webrtc::peer_connection::{RTCStatsReportEntry, StatsSelector};
        let pc = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.peers.get(&peer) {
                Some(p) if p.conn == conn => p.pc.clone(),
                _ => return,
            }
        };
        let report = pc
            .get_stats(std::time::Instant::now(), StatsSelector::None)
            .await;
        let selected = report.iter().find_map(|e| match e {
            RTCStatsReportEntry::Transport(t) if !t.selected_candidate_pair_id.is_empty() => {
                Some(t.selected_candidate_pair_id.clone())
            }
            _ => None,
        });
        let pair = report.iter().find_map(|e| match e {
            RTCStatsReportEntry::IceCandidatePair(p)
                if selected
                    .as_deref()
                    .map_or(p.nominated, |id| p.stats.id == id) =>
            {
                Some(p)
            }
            _ => None,
        });
        let candidate = |id: &str| {
            report.iter().find_map(|e| match e {
                RTCStatsReportEntry::LocalCandidate(c)
                | RTCStatsReportEntry::RemoteCandidate(c)
                    // Candidate entries are named `RTC…IceCandidate_<id>`;
                    // the pair names the bare `<id>`.
                    if c.stats.id == id || c.stats.id.ends_with(&format!("_{id}")) =>
                {
                    Some(format!(
                        "{:?} {}:{}",
                        c.candidate_type,
                        c.address.clone().unwrap_or_default(),
                        c.port
                    ))
                }
                _ => None,
            })
        };
        for p in report.iter().filter_map(|e| match e {
            RTCStatsReportEntry::IceCandidatePair(p) if p.current_round_trip_time > 0.0 => Some(p),
            _ => None,
        }) {
            tracing::info!(
                rtt_ms = (p.current_round_trip_time * 1000.0).round() as u64,
                local = candidate(&p.local_candidate_id)
                    .unwrap_or_else(|| p.local_candidate_id.clone()),
                remote = candidate(&p.remote_candidate_id)
                    .unwrap_or_else(|| p.remote_candidate_id.clone()),
                "webrtc: pair answered"
            );
        }
        let Some(pair) = pair else {
            tracing::info!(
                joined_ms = self.opened.elapsed().as_millis() as u64,
                "webrtc: connected (no pair in the stats)"
            );
            return;
        };
        tracing::info!(
            joined_ms = self.opened.elapsed().as_millis() as u64,
            rtt_ms = (pair.current_round_trip_time * 1000.0).round() as u64,
            local = candidate(&pair.local_candidate_id)
                .unwrap_or_else(|| pair.local_candidate_id.clone()),
            remote = candidate(&pair.remote_candidate_id)
                .unwrap_or_else(|| pair.remote_candidate_id.clone()),
            "webrtc: connected"
        );
    }

    /// Forget `peer`: close its connection, and tell the napplet it left
    /// (or, if it never joined and `failed`, that it failed). With `conn`,
    /// only if that is still the peer's connection.
    async fn drop_peer(&self, peer: &PublicKey, conn: Option<u64>, failed: bool) {
        let gone = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.peers.get(peer) {
                Some(p) if conn.is_none_or(|c| c == p.conn) => state.peers.remove(peer),
                _ => None,
            }
        };
        let Some(gone) = gone else { return };
        let _ = gone.pc.close().await;
        if gone.joined {
            self.emit(LinkEvent::Left {
                pubkey: peer.to_hex(),
            });
        } else if failed {
            self.emit(LinkEvent::Failed {
                pubkey: peer.to_hex(),
                reason: "ice failed".into(),
            });
        }
    }

    fn send(&self, payload: Payload) -> Result<(), &'static str> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut any = false;
        for p in state.peers.values().filter(|p| p.joined) {
            if let Some(tx) = &p.tx {
                if tx.try_send(payload.clone()).is_ok() {
                    any = true;
                }
            }
        }
        if any {
            Ok(())
        } else {
            Err(PEER_UNAVAILABLE)
        }
    }

    async fn admit(self: Arc<Self>, peer: PublicKey, accept: bool) {
        tracing::info!(accept, "webrtc: napplet answered the request");
        let held = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.requested.remove(&peer);
            let held = state.held_offers.remove(&peer);
            if accept {
                state.admitted.insert(peer);
            }
            held
        };
        if !accept {
            // A joined peer turned away later (the runtime does this past
            // its limits): closed. One never admitted was sent nothing.
            self.drop_peer(&peer, None, false).await;
            return;
        }
        match held {
            Some(offer) => self.answer(peer, offer).await,
            None => self.reach(peer).await,
        }
    }

    async fn close(self: Arc<Self>) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.stop.send(true);
        let (peers, listen) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.peers.drain().map(|(_, p)| p).collect::<Vec<_>>(),
                state.listen.take(),
            )
        };
        drop(listen);
        for p in peers {
            let _ = p.pc.close().await;
        }
        self.publish_presence("disconnect", None).await;
    }
}

/// webrtc-rs callbacks for one peer's connection.
struct PeerHandler {
    session: Weak<Session>,
    peer: PublicKey,
    conn: u64,
    gathered: watch::Sender<bool>,
}

#[async_trait]
impl PeerConnectionEventHandler for PeerHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.send(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            if let Some(session) = self.session.upgrade() {
                session.log_path(self.peer, self.conn).await;
            }
        }
        if matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            if let Some(session) = self.session.upgrade() {
                session
                    .drop_peer(
                        &self.peer,
                        Some(self.conn),
                        state == RTCPeerConnectionState::Failed,
                    )
                    .await;
            }
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        // Only the channel this session is for; anything else is closed.
        let label = dc.label().await.unwrap_or_default();
        if label == PING_CHANNEL {
            tokio::spawn(ping::run(dc, false));
            return;
        }
        let protocol = dc.protocol().await.unwrap_or_default();
        if label != session.spec.channel
            || protocol != session.spec.protocol.clone().unwrap_or_default()
        {
            let _ = dc.close().await;
            return;
        }
        session.attach(self.peer, self.conn, dc);
    }
}

/// The napplet's handle on a session.
struct SessionLink(Arc<Session>);

impl WebrtcLink for SessionLink {
    fn send(&self, payload: Payload) -> Result<(), &'static str> {
        self.0.send(payload)
    }

    fn admit(&self, pubkey: &str, accept: bool) {
        let Ok(peer) = PublicKey::from_hex(pubkey) else {
            return;
        };
        let session = self.0.clone();
        self.0
            .rt
            .spawn(async move { session.admit(peer, accept).await });
    }

    fn close(&self, _reason: Option<&str>) {
        let session = self.0.clone();
        self.0.rt.spawn(async move { session.close().await });
    }
}

impl Drop for SessionLink {
    fn drop(&mut self) {
        // The runtime dropped the session without closing it: close anyway,
        // so no connection or listen outlives it.
        if !self.0.closed.load(Ordering::SeqCst) {
            let session = self.0.clone();
            self.0.rt.spawn(async move { session.close().await });
        }
    }
}

/// A random id for one offer/answer exchange.
fn uuid_like() -> String {
    hex::encode(&Keys::generate().secret_key().as_secret_bytes()[..16])
}

#[cfg(test)]
mod tests;
