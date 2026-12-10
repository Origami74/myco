//! NAP-WEBRTC's peer connections: webrtc-rs, with NIP-100 signaling on relays.
//!
//! The runtime decides what a napplet may do (`myco_napplet_runtime::nap::webrtc`);
//! this is the carrying. One [`Session`] per `webrtc.open`, one webrtc-rs
//! peer connection per peer in it.
//!
//! Signaling is kind 25050 in two formats. A session over relays speaks both,
//! and answers each peer in the one it used:
//!
//! - **NIP-100's shape**, as Kehto's paja speaks it by default (below).
//! - **`soy-rtc/1`**, as napplet.soy and kernl speak it ([`soy`]): for a
//!   reliable, ordered session of a napplet whose author is known.
//!
//! The NIP-100 shape:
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
//! no `connect`, no offer, no answer. An offer that arrives first is held,
//! still encrypted, until the napplet decides. A refused peer is told only
//! that (`disconnect` with `reason: rejected`) and is not asked about again
//! in this session.
//!
//! Liveness (#149): an offer is re-sent until it is answered, and a
//! connection that has not joined after [`HANDSHAKE_TIMEOUT`] is given up
//! (`failed: timeout`), so one lost signal never strands a peer. A peer that
//! comes back (a new offer, or `connect` while we think it joined) replaces
//! its old connection, and losing a joined peer re-announces at once.
//!
//! Which key: the identity the user presents to this napplet
//! ([`OpenSpec::signer`]), or a fresh key when the napplet asks for
//! `ephemeral`.
//!
//! Binding: Myco's `disconnect` names the connections it ends (`s` tags,
//! their signal ids), so closing one session never ends another between the
//! same keys. Offers, answers and disconnects older than the session are
//! ignored, so none recorded from an earlier one can be replayed into it.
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
//!
//! Privacy of paths: candidates go only to admitted peers, but they are
//! addresses. The mesh address is derived from the node's key, so it names
//! this device for good: it is offered in a neighborhood, and to peers of a
//! session signed with the account (which names the user anyway), never to
//! the peers of an ephemeral session. A neighborhood session asks no STUN
//! server: its peers are on the mesh or the local network.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use bytes::BytesMut;
use myco_napplet_runtime::nap::neighbor::NeighborHost;
use myco_napplet_runtime::nap::webrtc::{
    IdentityMode, LinkEvent, LinkEvents, OpenSpec, Opened, Payload, Scope, WebrtcLink,
    WebrtcTransport, IDENTITY_UNAVAILABLE, MAX_PENDING_REQUESTS, PEER_UNAVAILABLE, REQUEST_TTL,
    SIGNALING_UNAVAILABLE,
};
use myco_napplet_runtime::{CvmListen, CvmRelays, Direction, OutboxResolver, RelayLane, Signer};
use nostr::nips::nip44;
use nostr::{Event, EventBuilder, EventId, Filter, Keys, Kind, PublicKey, Tag, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch, Notify, Semaphore};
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

/// How much longer than the runtime a request is held here. The runtime
/// starts its clock after ours, so a peer knocking as ours ran out would be
/// asked about again while the runtime still holds the old request.
const REQUEST_GRACE: Duration = Duration::from_secs(10);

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
/// unspecified address, the mesh only from our FIPS socket, and the mesh
/// first.
///
/// - A socket bound to `[::]:0` is offered as `:: <port>`, an address
///   nobody can send to; it is left out.
/// - The same candidate can appear twice; the second is left out.
/// - A mesh (`fd…`) address is kept only as `mesh`, the FIPS socket's own
///   address, and nowhere without it. The OS sockets bind every interface,
///   and with the VPN on one of them is the TUN with this node's `fd…`
///   address: that one goes too, so a session that must not offer the mesh
///   address (`mesh` is `None`) never does, whichever socket found it. A
///   candidate whose related address (`raddr`) is a mesh one goes as well.
/// - Every non-mesh host candidate goes out with [`other_host_priority`],
///   while the mesh candidate keeps the top one. The far side ranks pairs by
///   the priorities we send, so between two paths that both work it picks
///   the mesh: FIPS carries the connection whenever it can.
pub(crate) fn shape_candidates(sdp: &str, mesh: Option<std::net::SocketAddr>) -> String {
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
        let is_mesh = |ip: Option<std::net::IpAddr>| matches!(ip, Some(std::net::IpAddr::V6(v6)) if fips_host::netstack::is_mesh(&v6));
        let mesh_candidate = is_mesh(ip);
        if mesh_candidate {
            let ours = *kind == "host"
                && mesh.is_some_and(|m| Some(m.ip()) == ip && port.parse() == Ok(m.port()));
            if !ours {
                continue;
            }
        }
        let related = fields
            .iter()
            .position(|f| *f == "raddr")
            .and_then(|i| fields.get(i + 1))
            .and_then(|a| a.parse::<std::net::IpAddr>().ok());
        if is_mesh(related) {
            continue;
        }
        let key = format!(
            "{component} {} {address} {port} {kind}",
            transport.to_ascii_lowercase()
        );
        if !seen.insert(key) {
            continue;
        }
        let component: u32 = component.parse().unwrap_or(1);
        out.push_str("a=candidate:");
        if *kind == "host" && !mesh_candidate {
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
/// Bytes queued to one peer, at most, before `send` skips it: what waits in
/// our queue while its data channel is full.
const MAX_QUEUED_BYTES: usize = 1024 * 1024;
/// Bytes a data channel holds unacknowledged before a write waits. With
/// [`MAX_QUEUED_BYTES`], what one slow peer can hold in memory.
const SEND_BUFFER_LIMIT: usize = 1024 * 1024;
/// Signals remembered as seen, per session.
const SEEN_MEMORY: usize = 512;
/// Signals being handled at once, per session: past this, more are dropped.
const SIGNALS_IN_FLIGHT: usize = 32;
/// Peers we answered `connect` to, or refused, remembered per session.
const PEER_MEMORY: usize = 256;
/// `connect` replies to peers per minute, at most: each is a signature.
const REPLIES_PER_MINUTE: u32 = 30;
/// A connection that has not joined by then is given up (`timeout`).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// First gap before an unanswered offer is sent again; it doubles.
const RESEND_FIRST: Duration = Duration::from_secs(2);
/// How far a peer's clock may run behind ours for a signal to count as
/// made during this session.
const CLOCK_SKEW: u64 = 5;
/// The relays a session signals on, at most.
const MAX_RELAYS: usize = 12;

/// The STUN server used when nothing else is configured. It learns this
/// phone's public address when a session opens, nothing more.
pub(crate) const DEFAULT_STUN: &[&str] = &["stun:stun.cloudflare.com:3478"];

mod fips_socket;
mod soy;

/// The mesh stack to put a FIPS socket on, when there is one.
pub(crate) type MeshStack = Arc<dyn Fn() -> Option<fips_host::netstack::Netstack> + Send + Sync>;

/// The device's WebRTC: shared by every window.
pub(crate) struct CoreWebrtc {
    relays: Arc<dyn CvmRelays>,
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
    /// [`HANDSHAKE_TIMEOUT`], shorter in tests.
    handshake_timeout: Duration,
    /// Whether sessions speak the NIP-100 shape. Off only in tests, to
    /// check `soy-rtc/1` on its own.
    nip100: bool,
}

impl CoreWebrtc {
    pub(crate) fn new(
        relays: Arc<dyn CvmRelays>,
        resolver: Option<Arc<dyn OutboxResolver>>,
        fallback: Vec<String>,
        ice_servers: Vec<String>,
    ) -> Self {
        Self {
            relays,
            resolver,
            fallback,
            ice_servers,
            udp_addrs: vec!["0.0.0.0:0".into(), "[::]:0".into()],
            mesh: Arc::new(|| None),
            neighbors: None,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            nip100: true,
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

    /// Give a connection up sooner than [`HANDSHAKE_TIMEOUT`].
    #[cfg(test)]
    pub(crate) fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Bind peer connections here instead of every interface.
    /// Speak only `soy-rtc/1`, as napplet.soy and kernl do.
    #[cfg(test)]
    pub(crate) fn soy_only(mut self) -> Self {
        self.nip100 = false;
        self
    }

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

/// A set that remembers the last `cap` things put in it.
struct Recent<T> {
    order: VecDeque<T>,
    set: HashSet<T>,
    cap: usize,
}

impl<T: Hash + Eq + Clone> Recent<T> {
    fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
            cap,
        }
    }

    fn contains(&self, item: &T) -> bool {
        self.set.contains(item)
    }

    /// True when `item` was not there.
    fn insert(&mut self, item: T) -> bool {
        if !self.set.insert(item.clone()) {
            return false;
        }
        if self.order.len() >= self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        self.order.push_back(item);
        true
    }

    fn remove(&mut self, item: &T) {
        if self.set.remove(item) {
            self.order.retain(|i| i != item);
        }
    }
}

/// What a session remembers of the peers it heard, at most `cap` of them.
/// When full, the one heard from least recently goes, unless it is in
/// `keep` (connected, being connected, asked about or admitted): throwaway
/// keys that said hello once cannot lock real peers out.
struct Heard<V> {
    map: HashMap<PublicKey, (V, u64)>,
    tick: u64,
    cap: usize,
}

impl<V> Heard<V> {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            tick: 0,
            cap,
        }
    }

    fn get(&self, peer: &PublicKey) -> Option<&V> {
        self.map.get(peer).map(|(v, _)| v)
    }

    fn contains_key(&self, peer: &PublicKey) -> bool {
        self.map.contains_key(peer)
    }

    fn remove(&mut self, peer: &PublicKey) {
        self.map.remove(peer);
    }

    /// `peer` was heard from again.
    fn touch(&mut self, peer: &PublicKey) {
        self.tick += 1;
        if let Some((_, heard)) = self.map.get_mut(peer) {
            *heard = self.tick;
        }
    }

    /// Remember `value` for `peer`, heard now. False if every place is held
    /// by a peer in `keep`.
    fn insert(&mut self, peer: PublicKey, value: V, keep: &HashSet<PublicKey>) -> bool {
        if !self.map.contains_key(&peer) && self.map.len() >= self.cap {
            let oldest = self
                .map
                .iter()
                .filter(|(k, _)| !keep.contains(*k))
                .min_by_key(|(_, (_, heard))| *heard)
                .map(|(k, _)| *k);
            match oldest {
                Some(k) => {
                    self.map.remove(&k);
                }
                None => return false,
            }
        }
        self.tick += 1;
        self.map.insert(peer, (value, self.tick));
        true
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
    /// Myco's, on an offer: the session (`n`) it is for, as the offerer last
    /// heard the peer name it. Another session of the same key ignores it,
    /// so two sessions on one device never both answer. Absent (paja), any
    /// session takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    n: Option<String>,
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
        // The napplet's presented identity is asked only when it is used: an
        // ephemeral session wakes no signer.
        let fresh = || {
            let keys = Keys::generate();
            let me = keys.public_key();
            (SigKey::Own(keys), me, IdentityMode::Ephemeral)
        };
        let (key, me, identity) = match spec.identity {
            Some(IdentityMode::Ephemeral) => fresh(),
            Some(IdentityMode::Account) => match spec.signer.public_key().await {
                Ok(me) => (SigKey::User(spec.signer.clone()), me, IdentityMode::Account),
                Err(_) => return Err(IDENTITY_UNAVAILABLE),
            },
            None => match spec.signer.public_key().await {
                Ok(me) => (SigKey::User(spec.signer.clone()), me, IdentityMode::Account),
                Err(_) => fresh(),
            },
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
        // A neighborhood's peers are on the mesh or the local network: no
        // STUN server learns this phone's address for them.
        let in_neighborhood = matches!(route, Route::Neighborhood { .. });
        let ice_servers = if in_neighborhood {
            Vec::new()
        } else {
            self.ice_servers.clone()
        };
        // The mesh address names this device for good: never to the peers of
        // a session that hides who signs it.
        let mesh_path = in_neighborhood || identity == IdentityMode::Account;
        let channel_tag = channel_tag(&spec.channel, spec.protocol.as_deref());
        // `soy-rtc/1` too, so napplet.soy and kernl meet this session.
        let soy_channel = soy::channel(&spec);
        let soy_wire = match (&route, soy::namespace(&spec)) {
            (Route::Relays(_), Some(ns)) if soy::carries(&spec) => Some(soy::wire(
                &ns,
                &me.to_hex(),
                &spec.scope,
                &soy_channel,
                spec.protocol.as_deref(),
            )),
            _ => None,
        };
        let session = Arc::new(Session {
            me,
            key,
            room_hash,
            named,
            spec,
            route,
            relays: self.relays.clone(),
            ice_servers,
            udp_addrs: self.udp_addrs.clone(),
            mesh: self.mesh.clone(),
            mesh_path,
            channel_tag,
            nonce: uuid_like(),
            soy_wire,
            soy_channel,
            handshake_timeout: self.handshake_timeout,
            nip100: self.nip100,
            events,
            closed: AtomicBool::new(false),
            state: Mutex::new(State::default()),
            stop: watch::channel(false).0,
            announce_now: Notify::new(),
            in_flight: Arc::new(Semaphore::new(SIGNALS_IN_FLIGHT)),
            opened: std::time::Instant::now(),
            opened_at: Timestamp::now().as_secs(),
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
            let Some(session) = weak.upgrade() else {
                return;
            };
            // The same signal arrives once per relay: verified once. Bounded,
            // so a flood costs dropped signals, not tasks.
            if session.seen(&event.id) {
                return;
            }
            let Ok(permit) = session.in_flight.clone().try_acquire_owned() else {
                tracing::debug!("webrtc: signal dropped: too many at once");
                return;
            };
            let rt = session.rt.clone();
            rt.spawn(async move {
                session.on_signal(event).await;
                drop(permit);
            });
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
                let mut filters = vec![filter];
                if let Some(wire) = &session.soy_wire {
                    filters.push(
                        Filter::new()
                            .kind(Kind::Custom(KIND_SIGNAL))
                            .custom_tag(nostr::SingleLetterTag::lowercase(nostr::Alphabet::D), wire)
                            .since(Timestamp::now() - 10),
                    );
                }
                let held = self.relays.listen(&listen, filters, deliver).await;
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
    /// When this connection began (unix seconds): signals about the peer
    /// from before it are about an older one.
    since: u64,
    /// The answer we sent, to send again when the peer repeats its offer.
    answer: Option<RTCSessionDescription>,
    /// The offer that answer is for, as [`offer_identity`] names it: only a
    /// repeat of that offer gets the same answer.
    offer: Option<String>,
    /// Payloads to this peer, in order. `None` until its channel exists.
    tx: Option<mpsc::Sender<Payload>>,
    /// Bytes in `tx` and not yet written.
    queued: Arc<AtomicUsize>,
    /// The FIPS socket's address, if this connection has one: the only
    /// mesh candidate it offers ([`shape_candidates`]).
    mesh: Option<std::net::SocketAddr>,
}

struct State {
    peers: HashMap<PublicKey, Peer>,
    /// Peers a connection is being made to: reserved before any await, so
    /// two signals for one peer make one connection.
    connecting: HashSet<PublicKey>,
    next_conn: u64,
    /// Admitted by the napplet, until they leave.
    admitted: HashSet<PublicKey>,
    /// Asked about, not answered yet, and when: at most
    /// [`MAX_PENDING_REQUESTS`], each for [`REQUEST_TTL`] and [`REQUEST_GRACE`].
    requested: HashMap<PublicKey, std::time::Instant>,
    /// Offers from peers asked about, still encrypted.
    held_offers: HashMap<PublicKey, Event>,
    /// Refused by the napplet: not asked about again in this session.
    refused: Recent<PublicKey>,
    /// Peers whose `connect` was answered with ours.
    acked: Recent<PublicKey>,
    /// Signals handled.
    seen: Recent<EventId>,
    /// `connect` replies this minute: (minute, count).
    replies: (u64, u32),
    /// The session each peer last said it is (`n`), and when it said so
    /// (the `connect`'s `created_at`), at most [`PEER_MEMORY`].
    nonces: Heard<(String, u64)>,
    /// Peers heard in `soy-rtc/1`, with the run (nonce) they said `hello`
    /// from, at most [`PEER_MEMORY`].
    soy_peers: Heard<String>,
    /// `<key>:<nonce>` of runs replaced by a newer one: ignored.
    soy_retired: Recent<String>,
    listen: Option<CvmListen>,
}

impl State {
    /// Whether `peer` is to be asked about, and if so whether for the first
    /// time. A request unanswered for [`REQUEST_TTL`] and [`REQUEST_GRACE`]
    /// is forgotten, after the runtime forgets it, so peers that knock and
    /// go cannot hold the places.
    fn ask(&mut self, peer: &PublicKey, now: std::time::Instant) -> Option<bool> {
        if self.refused.contains(peer) {
            return None;
        }
        self.requested
            .retain(|_, asked| now.duration_since(*asked) < REQUEST_TTL + REQUEST_GRACE);
        self.held_offers
            .retain(|p, _| self.requested.contains_key(p));
        if self.requested.contains_key(peer) {
            return Some(false);
        }
        if self.requested.len() >= MAX_PENDING_REQUESTS {
            tracing::debug!("webrtc: request not asked: too many waiting");
            return None;
        }
        self.requested.insert(*peer, now);
        Some(true)
    }

    /// Peers whose memory must not be evicted: connected, being connected,
    /// asked about, or admitted.
    fn in_use(&self) -> HashSet<PublicKey> {
        self.peers
            .keys()
            .chain(&self.connecting)
            .chain(self.requested.keys())
            .chain(&self.admitted)
            .copied()
            .collect()
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            peers: HashMap::new(),
            connecting: HashSet::new(),
            next_conn: 0,
            admitted: HashSet::new(),
            requested: HashMap::new(),
            held_offers: HashMap::new(),
            refused: Recent::new(PEER_MEMORY),
            acked: Recent::new(PEER_MEMORY),
            seen: Recent::new(SEEN_MEMORY),
            replies: (0, 0),
            nonces: Heard::new(PEER_MEMORY),
            soy_peers: Heard::new(PEER_MEMORY),
            soy_retired: Recent::new(PEER_MEMORY),
            listen: None,
        }
    }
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
    /// Whether this session offers the mesh path at all.
    mesh_path: bool,
    /// This session's channel and protocol, as the `c` tag names them.
    channel_tag: String,
    /// This session, as the `n` tag names it (and `soy-rtc/1`'s `nonce`).
    nonce: String,
    /// This session's `soy-rtc/1` address, when it can be carried in that
    /// format too (over relays, reliable and ordered, a known napplet).
    soy_wire: Option<String>,
    /// The channel label a `soy-rtc/1` peer uses.
    soy_channel: String,
    handshake_timeout: Duration,
    /// Whether this session speaks the NIP-100 shape (always, outside tests).
    nip100: bool,
    events: LinkEvents,
    closed: AtomicBool,
    state: Mutex<State>,
    /// Flipped once, when the session closes: stops the announcer.
    stop: watch::Sender<bool>,
    /// Wakes the announcer at once (a joined peer was lost).
    announce_now: Notify,
    /// Signals being handled ([`SIGNALS_IN_FLIGHT`]).
    in_flight: Arc<Semaphore>,
    /// When the session was opened: how long joining took, for the log.
    opened: std::time::Instant,
    /// The same, in unix seconds: replies older than this are not to us.
    opened_at: u64,
    /// The runtime the session was opened on. The window calls `admit` and
    /// `close` from its own thread, outside any runtime (closing a window
    /// runs on Kotlin's main thread), so work they start goes here.
    rt: tokio::runtime::Handle,
}

impl Session {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the signal `id` was handled already.
    fn seen(&self, id: &EventId) -> bool {
        self.lock().seen.contains(id)
    }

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
                        if session.nip100 {
                            session.publish_presence("connect", None).await;
                        }
                        session.soy_hello().await;
                    }
                }
                let Some(session) = weak.upgrade() else {
                    return;
                };
                tokio::select! {
                    _ = tokio::time::sleep(gap) => {
                        gap = (gap * 2).min(ANNOUNCE_MAX);
                    }
                    // A joined peer was lost: say we are here again, now.
                    _ = session.announce_now.notified() => gap = ANNOUNCE_FIRST,
                    _ = stop.changed() => return,
                }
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
        // Myco's, on presence: which channel, and which session of ours.
        // Runtimes that do not send them are read as before.
        if kind == "connect" || kind == "disconnect" {
            tags.push(Tag::custom(
                nostr::TagKind::custom("c"),
                [self.channel_tag.as_str()],
            ));
            tags.push(Tag::custom(
                nostr::TagKind::custom("n"),
                [self.nonce.as_str()],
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
        // Once closed, only the `disconnect` goes out: a `connect` signed
        // before the close must not land after it.
        let late = || what != "disconnect" && self.closed.load(Ordering::SeqCst);
        if late() {
            return;
        }
        let started = std::time::Instant::now();
        let builder = EventBuilder::new(Kind::Custom(KIND_SIGNAL), content).tags(tags);
        let Ok(event) = self.key.sign(builder, self.me).await else {
            tracing::debug!("webrtc: signaling not signed");
            return;
        };
        if late() {
            return;
        }
        match &self.route {
            Route::Relays(relays) => {
                let ok = self.relays.publish(relays, &event, PUBLISH_TIMEOUT).await;
                tracing::debug!(signal = %what, ok, ms = started.elapsed().as_millis() as u64, "webrtc: signal sent to relays");
            }
            Route::Neighborhood { host, address } => {
                let result = host.publish(&self.spec.napplet, address, event).await;
                tracing::debug!(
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
        if let Some(wire) = &self.soy_wire {
            let d = event
                .tags
                .iter()
                .find(|t| t.kind().as_str() == "d")
                .and_then(|t| t.content());
            if d == Some(wire.as_str()) {
                return self.on_soy(event).await;
            }
        }
        if !self.nip100 {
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
        if !self.lock().seen.insert(event.id) {
            return;
        }
        // Presence for another channel between the same keys: not ours.
        if tag("c").first().is_some_and(|c| *c != self.channel_tag) {
            return;
        }
        tracing::debug!(signal = %what, "webrtc: signal received");
        let at = event.created_at.as_secs();
        // Everything but `connect` answers something of this session's: one
        // from before it opened is a leftover or a replay.
        if what != "connect" && at + CLOCK_SKEW < self.opened_at {
            tracing::debug!(signal = %what, "webrtc: signal dropped: older than the session");
            return;
        }
        match what.as_str() {
            "connect" => {
                let nonce = tag("n").into_iter().next();
                self.on_connect(peer, at, nonce).await
            }
            "disconnect" => {
                let reason = tag("reason").into_iter().next();
                self.on_disconnect(peer, at, &tag("s"), reason.as_deref())
                    .await
            }
            "offer" => self.on_offer(peer, event, at).await,
            "answer" => {
                // Only to an offer of ours: nothing is decrypted for a peer
                // we are not connecting to.
                let ours =
                    self.me.to_hex() < peer.to_hex() && self.lock().peers.contains_key(&peer);
                if !ours {
                    return;
                }
                if let Some(payload) = self.open_description(&peer, &event, "answer").await {
                    self.on_answer(peer, payload).await;
                }
            }
            _ => {}
        }
    }

    /// The nonce to answer `peer` at, if it speaks `soy-rtc/1`: heard saying
    /// `hello`, and not a Myco (which says `connect` with its `n`).
    fn soy_dialect(&self, peer: &PublicKey) -> Option<String> {
        let state = self.lock();
        if state.nonces.contains_key(peer) {
            return None;
        }
        state.soy_peers.get(peer).cloned()
    }

    /// `soy-rtc/1` presence: plaintext, to the room.
    async fn soy_hello(&self) {
        if self.soy_wire.is_some() {
            self.soy_send("hello", None, None).await;
        }
    }

    /// One `soy-rtc/1` signal: `hello` to the room, or an offer or answer
    /// encrypted to `to` (the peer, and the nonce it is addressed to).
    async fn soy_send(&self, kind: &str, to: Option<(PublicKey, &str)>, sdp: Option<String>) {
        let Some(wire) = &self.soy_wire else {
            return;
        };
        let body = soy::Body {
            v: soy::PROFILE.into(),
            wire: wire.clone(),
            nonce: self.nonce.clone(),
            kind: kind.into(),
            to: to.map(|(_, nonce)| nonce.to_string()),
            sdp,
            realtime: None,
        };
        let Ok(plain) = serde_json::to_string(&body) else {
            return;
        };
        let expires = Timestamp::from(Timestamp::now().as_secs() + soy::SIGNAL_LIFETIME_S);
        let mut tags = vec![
            Tag::custom(nostr::TagKind::custom("d"), [wire.as_str()]),
            Tag::expiration(expires),
        ];
        let content = match to {
            Some((peer, _)) => {
                tags.push(Tag::public_key(peer));
                let Ok(cipher) = self.key.encrypt(&peer, &plain).await else {
                    tracing::debug!("webrtc: soy-rtc signal not encrypted");
                    return;
                };
                cipher
            }
            None => plain,
        };
        self.publish(tags, content).await;
    }

    /// One `soy-rtc/1` signal for this session (its `d` is ours).
    async fn on_soy(self: Arc<Self>, event: Event) {
        let Some(wire) = self.soy_wire.clone() else {
            return;
        };
        let now = Timestamp::now().as_secs();
        if now.abs_diff(event.created_at.as_secs()) > soy::SIGNAL_LIFETIME_S {
            return;
        }
        let peer = event.pubkey;
        if !self.allows(&peer) || !self.lock().seen.insert(event.id) {
            return;
        }
        let recipient = event
            .tags
            .iter()
            .find(|t| t.kind().as_str() == "p")
            .and_then(|t| t.content())
            .map(str::to_string);
        if recipient.as_ref().is_some_and(|r| *r != self.me.to_hex()) {
            return;
        }
        // Addressed (an offer or answer): nothing is decrypted, and no signer
        // asked, for a peer we never heard say `hello`, or one the napplet
        // has not let in. Asked about, it offers again once admitted.
        if recipient.is_some() {
            if !self.lock().soy_peers.contains_key(&peer) {
                return;
            }
            if self.hold_for_admission(&peer) {
                return;
            }
        }
        let plain = match &recipient {
            Some(_) => match self.key.decrypt(&peer, &event.content).await {
                Ok(plain) => plain,
                Err(_) => return,
            },
            None => event.content.clone(),
        };
        let Ok(body) = serde_json::from_str::<soy::Body>(&plain) else {
            return;
        };
        if !body.shaped(&wire)
            || !body.reliable()
            || self
                .lock()
                .soy_retired
                .contains(&format!("{}:{}", peer.to_hex(), body.nonce))
        {
            return;
        }
        tracing::debug!(signal = %body.kind, "webrtc: soy-rtc signal received");
        if recipient.is_none() {
            if body.kind == "hello" {
                self.soy_meet(peer, body.nonce).await;
            }
            return;
        }
        // Addressed: to this run of ours, from the run of theirs we met.
        let known = self.lock().soy_peers.get(&peer).cloned();
        let Some(sdp) = body.sdp.filter(|s| s.len() <= soy::MAX_SDP) else {
            return;
        };
        if known.as_deref() != Some(body.nonce.as_str())
            || body.to.as_deref() != Some(self.nonce.as_str())
        {
            return;
        }
        let at = event.created_at.as_secs();
        let signal_id = format!("{}{}", soy::SIGNAL_ID_PREFIX, body.nonce);
        let payload = SignalPayload {
            version: 1,
            signal_id,
            channel: self.spec.channel.clone(),
            protocol: self.spec.protocol.clone(),
            description: Description {
                kind: body.kind.clone(),
                sdp,
            },
            ordered: None,
            max_retransmits: None,
            n: None,
        };
        match body.kind.as_str() {
            // The lower key offers; an offer the wrong way round is not ours.
            // Admitted, or no admission asked (checked above, before
            // decrypting).
            "offer" if peer.to_hex() < self.me.to_hex() => self.offered(peer, payload, at).await,
            "answer" if self.me.to_hex() < peer.to_hex() => self.on_answer(peer, payload).await,
            _ => {}
        }
    }

    /// A `hello`: a peer in the room, or one that came back as a new run.
    async fn soy_meet(self: Arc<Self>, peer: PublicKey, nonce: String) {
        let stale = {
            let mut state = self.lock();
            let keep = state.in_use();
            match state.soy_peers.get(&peer).cloned() {
                Some(known) if known == nonce => {
                    state.soy_peers.touch(&peer);
                    return;
                }
                Some(known) => {
                    // It reloaded: its old run is gone, and anything that run
                    // still sends is ignored.
                    state
                        .soy_retired
                        .insert(format!("{}:{known}", peer.to_hex()));
                    state.soy_peers.insert(peer, nonce, &keep);
                    state.peers.get(&peer).map(|p| p.conn)
                }
                None => {
                    if !state.soy_peers.insert(peer, nonce, &keep) {
                        return;
                    }
                    None
                }
            }
        };
        if let Some(conn) = stale {
            tracing::info!("webrtc: a soy-rtc peer came back: reconnecting");
            self.drop_peer(&peer, Some(conn), None).await;
        }
        // Say we are here too, once per new run, within the reply budget.
        let reply = {
            let mut state = self.lock();
            let minute = Timestamp::now().as_secs() / 60;
            if state.replies.0 != minute {
                state.replies = (minute, 0);
            }
            if state.replies.1 >= REPLIES_PER_MINUTE {
                false
            } else {
                state.replies.1 += 1;
                true
            }
        };
        if reply {
            self.soy_hello().await;
        }
        if self.lock().peers.contains_key(&peer) || self.hold_for_admission(&peer) {
            return;
        }
        self.reach(peer).await;
    }

    /// The offer or answer in `event`, if it is one for this session.
    async fn open_description(
        &self,
        peer: &PublicKey,
        event: &Event,
        kind: &str,
    ) -> Option<SignalPayload> {
        let plain = self.key.decrypt(peer, &event.content).await.ok()?;
        let payload = serde_json::from_str::<SignalPayload>(&plain).ok()?;
        if !self.matches(&payload) || payload.description.kind != kind {
            tracing::info!(
                signal = kind,
                "webrtc: signal dropped: other channel or semantics"
            );
            return None;
        }
        tracing::debug!(
            signal = kind,
            candidates = %candidate_lines(&payload.description.sdp),
            "webrtc: description received"
        );
        Some(payload)
    }

    /// A peer ends its side. Myco names the connections it ends (`s`); a
    /// runtime that does not is believed for a connection older than its
    /// signal.
    async fn on_disconnect(&self, peer: PublicKey, at: u64, ends: &[String], reason: Option<&str>) {
        let rejected = reason == Some("rejected");
        let conn = {
            let state = self.lock();
            match state.peers.get(&peer) {
                Some(p) => {
                    let named = if ends.is_empty() {
                        at + CLOCK_SKEW >= p.since
                    } else {
                        ends.contains(&p.signal_id)
                    };
                    if !named {
                        tracing::debug!("webrtc: disconnect for another connection ignored");
                        return;
                    }
                    Some(p.conn)
                }
                None => None,
            }
        };
        match conn {
            Some(conn) => {
                let reason = rejected.then_some("rejected");
                self.drop_peer(&peer, Some(conn), reason).await;
            }
            // Turned away before any connection: say so, once.
            None if rejected && self.lock().refused.insert(peer) => {
                self.emit(LinkEvent::Failed {
                    pubkey: peer.to_hex(),
                    reason: "rejected".into(),
                });
            }
            None => {}
        }
        self.lock().acked.remove(&peer);
    }

    /// Same channel, protocol and delivery semantics, and (when it says) for
    /// this session, or not a peer of ours.
    fn matches(&self, p: &SignalPayload) -> bool {
        p.version == 1
            && p.channel == self.spec.channel
            && p.protocol == self.spec.protocol
            && p.ordered.unwrap_or(true) == self.spec.ordered
            && p.max_retransmits == self.spec.max_retransmits
            && p.n.as_ref().is_none_or(|n| *n == self.nonce)
    }

    /// Ask the napplet before anything reaches `peer`: once, and again if
    /// the request runs out unanswered. True when it still has to answer.
    /// Also true for a refused peer, and one past [`MAX_PENDING_REQUESTS`]:
    /// nothing goes to either.
    fn hold_for_admission(&self, peer: &PublicKey) -> bool {
        if !self.needs_admission(peer) {
            return false;
        }
        let first = self.lock().ask(peer, std::time::Instant::now());
        if first == Some(true) {
            self.emit(LinkEvent::Request {
                pubkey: peer.to_hex(),
                identity: None,
            });
        }
        true
    }

    async fn on_connect(self: Arc<Self>, peer: PublicKey, at: u64, nonce: Option<String>) {
        let stale = {
            let mut state = self.lock();
            if state.refused.contains(&peer) || state.connecting.contains(&peer) {
                return;
            }
            let known = state.nonces.get(&peer).cloned();
            if let (Some(n), Some((k, k_at))) = (&nonce, &known) {
                // Another session's `connect`, no newer than the one we
                // know: an older session of theirs, arriving late.
                if n != k && at <= *k_at {
                    tracing::debug!("webrtc: connect from an older session ignored");
                    return;
                }
            }
            let came_back = match (&nonce, &known) {
                // Myco says which session it is: a new one came back.
                (Some(n), Some((k, _))) => n != k,
                // A runtime that does not: a `connect` after we joined.
                _ => state.peers.get(&peer).is_some_and(|p| at > p.since),
            };
            if let Some(n) = nonce {
                if known.as_ref().is_none_or(|(k, _)| *k != n) {
                    // A new session of theirs has not heard our reply.
                    state.acked.remove(&peer);
                }
                let at = known
                    .as_ref()
                    .filter(|(k, _)| *k == n)
                    .map_or(at, |(_, k_at)| at.max(*k_at));
                let keep = state.in_use();
                state.nonces.insert(peer, (n, at), &keep);
            }
            match state.peers.get(&peer) {
                // Joined, and it says it is here again: it lost us (reloaded,
                // or its side failed first). The old connection goes.
                Some(p) if p.joined && came_back => Some(p.conn),
                // Still connecting: the handshake timeout settles it.
                Some(_) => return,
                None if state.peers.len() >= MAX_PEERS => {
                    tracing::info!("webrtc: connect ignored: session full");
                    return;
                }
                None => None,
            }
        };
        if let Some(conn) = stale {
            tracing::info!("webrtc: a joined peer announced again: reconnecting");
            self.drop_peer(&peer, Some(conn), None).await;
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
        } else if self.soy_dialect(&peer).is_some() || !self.nip100 {
            // It offers; our `hello` already told it we are here.
        } else {
            let reply = {
                let mut state = self.lock();
                let minute = Timestamp::now().as_secs() / 60;
                if state.replies.0 != minute {
                    state.replies = (minute, 0);
                }
                if state.acked.contains(&peer) || state.replies.1 >= REPLIES_PER_MINUTE {
                    false
                } else {
                    state.replies.1 += 1;
                    state.acked.insert(peer)
                }
            };
            if reply {
                self.publish_presence("connect", Some(peer)).await;
            }
        }
    }

    fn channel_init(&self, soy: bool) -> RTCDataChannelInit {
        if soy {
            // `soy-rtc/1`: reliable, ordered, and no protocol on the channel.
            return RTCDataChannelInit {
                ordered: true,
                ..Default::default()
            };
        }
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
        self: &Arc<Self>,
        peer: PublicKey,
        conn: u64,
        made: Option<(
            Arc<dyn PeerConnection>,
            String,
            Option<std::net::SocketAddr>,
        )>,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.connecting.remove(&peer);
        let Some((pc, signal_id, mesh)) = made else {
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
                since: Timestamp::now().as_secs(),
                answer: None,
                offer: None,
                tx: None,
                queued: Arc::new(AtomicUsize::new(0)),
                mesh,
            },
        );
        drop(state);
        self.watch_handshake(peer, conn);
        true
    }

    /// Give `conn` up if it has not joined in [`HANDSHAKE_TIMEOUT`]: a lost
    /// answer or a peer that went away must not hold its place for good.
    fn watch_handshake(self: &Arc<Self>, peer: PublicKey, conn: u64) {
        let weak = Arc::downgrade(self);
        let timeout = self.handshake_timeout;
        self.rt.spawn(async move {
            tokio::time::sleep(timeout).await;
            let Some(session) = weak.upgrade() else {
                return;
            };
            let waiting = matches!(
                session.lock().peers.get(&peer),
                Some(p) if p.conn == conn && !p.joined
            );
            if waiting {
                tracing::info!("webrtc: peer gave no answer in time");
                session.drop_peer(&peer, Some(conn), Some("timeout")).await;
            }
        });
    }

    async fn new_pc(
        self: &Arc<Self>,
        peer: PublicKey,
        conn: u64,
    ) -> Option<(
        Arc<dyn PeerConnection>,
        watch::Receiver<bool>,
        Option<std::net::SocketAddr>,
    )> {
        let (gathered_tx, gathered_rx) = watch::channel(false);
        let handler = Arc::new(PeerHandler {
            session: Arc::downgrade(self),
            peer,
            conn,
            gathered: gathered_tx,
        });
        let build = |mdns: bool| {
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
            let mut settings = webrtc::peer_connection::SettingEngineBuilder::new()
                .with_host_acceptance_min_wait(Some(HOST_ACCEPTANCE_WAIT));
            if !mdns {
                settings =
                    settings.with_multicast_dns_mode(rtc::ice::mdns::MulticastDnsMode::Disabled);
            }
            let settings = settings.build();
            let (fips, mesh) = self.fips_socket();
            let built = PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_setting_engine(settings)
                .with_handler(handler.clone())
                .with_udp_addrs(self.udp_addrs.clone())
                .with_udp_sockets(fips)
                .with_data_channel_send_buffer_limit(SEND_BUFFER_LIMIT)
                .build();
            async move { built.await.map(|pc| (pc, mesh)) }
        };
        let (pc, mesh) = match build(true).await {
            Ok(pc) => pc,
            // webrtc-rs opens a multicast socket for mDNS on every build, and
            // its failure fails the build. A phone with no usable network
            // (Wi-Fi and mobile data off, only a placeholder interface left)
            // can't join the group: "No such device". The mesh may still
            // reach the peer, and mDNS only resolves another runtime's
            // `.local` names: build again without it.
            Err(e) => {
                tracing::info!("webrtc: no mDNS socket ({e}); without mDNS");
                match build(false).await {
                    Ok(pc) => pc,
                    Err(e) => {
                        tracing::warn!("webrtc: peer connection not made: {e}");
                        return None;
                    }
                }
            }
        };
        Some((Arc::new(pc), gathered_rx, mesh))
    }

    /// A FIPS socket for one peer connection, and its address, if this
    /// process runs the mesh stack and the session offers it. Freed with the
    /// connection.
    fn fips_socket(
        &self,
    ) -> (
        Vec<Arc<dyn webrtc::runtime::AsyncUdpSocket>>,
        Option<std::net::SocketAddr>,
    ) {
        if !self.mesh_path {
            return (Vec::new(), None);
        }
        let Some(stack) = (self.mesh)() else {
            return (Vec::new(), None);
        };
        match stack.bind_udp(0) {
            Ok(socket) => {
                let addr = std::net::SocketAddr::V6(socket.local_addr());
                (vec![Arc::new(fips_socket::FipsUdp(socket))], Some(addr))
            }
            Err(e) => {
                tracing::debug!("webrtc: no mesh socket: {e}");
                (Vec::new(), None)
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

    /// `to`: the peer's session an offer is for (see [`SignalPayload::n`]).
    async fn send_description(
        &self,
        peer: PublicKey,
        signal_id: &str,
        desc: &RTCSessionDescription,
        to: Option<&str>,
    ) {
        let kind = desc.sdp_type.to_string();
        // Only this connection's FIPS socket may offer a mesh address.
        let mesh = self.lock().peers.get(&peer).and_then(|p| p.mesh);
        let sdp = shape_candidates(&desc.sdp, mesh);
        tracing::debug!(
            signal = %kind,
            candidates = %candidate_lines(&sdp),
            "webrtc: description sent"
        );
        if let Some(to) = signal_id.strip_prefix(soy::SIGNAL_ID_PREFIX) {
            return self.soy_send(&kind, Some((peer, to)), Some(sdp)).await;
        }
        let payload = SignalPayload {
            version: 1,
            signal_id: signal_id.to_string(),
            channel: self.spec.channel.clone(),
            protocol: self.spec.protocol.clone(),
            description: Description {
                kind: kind.clone(),
                sdp,
            },
            ordered: (!self.spec.ordered).then_some(false),
            max_retransmits: self.spec.max_retransmits,
            n: to.map(str::to_string),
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
        // A `soy-rtc/1` peer's connection is named by its nonce.
        let soy = self.soy_dialect(&peer);
        let signal_id = match &soy {
            Some(nonce) => format!("{}{nonce}", soy::SIGNAL_ID_PREFIX),
            None => uuid_like(),
        };
        let Some((pc, gathered, mesh)) = made else {
            self.settle(peer, conn, None);
            return;
        };
        if !self.settle(peer, conn, Some((pc.clone(), signal_id.clone(), mesh))) {
            return;
        }
        let failed = |session: Arc<Self>| async move {
            session
                .drop_peer(&peer, Some(conn), Some("ice failed"))
                .await
        };
        let label = if soy.is_some() {
            &self.soy_channel
        } else {
            &self.spec.channel
        };
        let Ok(dc) = pc
            .create_data_channel(label, Some(self.channel_init(soy.is_some())))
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
        let Some(desc) = pc.local_description().await else {
            return;
        };
        // Sent again, backing off, until it is answered: a lost offer or a
        // peer that was not listening yet must not strand the connection.
        // The handshake timeout ends this.
        // For the session of theirs we heard: one offer, one answer, even
        // with two sessions of that key on one device.
        let to = self.lock().nonces.get(&peer).map(|(n, _)| n.clone());
        let mut gap = RESEND_FIRST;
        loop {
            self.send_description(peer, &signal_id, &desc, to.as_deref())
                .await;
            tokio::time::sleep(gap).await;
            gap *= 2;
            let unanswered = matches!(
                self.lock().peers.get(&peer),
                Some(p) if p.conn == conn && !p.joined
            ) && pc.remote_description().await.is_none();
            if !unanswered || self.closed.load(Ordering::SeqCst) {
                return;
            }
        }
    }

    async fn on_offer(self: Arc<Self>, peer: PublicKey, event: Event, at: u64) {
        let admitted = !self.spec.napplet_admits || self.lock().admitted.contains(&peer);
        if !admitted {
            // Held encrypted: nothing is decrypted (no signer is asked) for a
            // peer the napplet has not let in.
            if !self.hold_for_admission(&peer) {
                return;
            }
            let mut state = self.lock();
            if state.requested.contains_key(&peer) {
                tracing::info!("webrtc: offer held until the napplet admits");
                state.held_offers.insert(peer, event);
            }
            return;
        }
        let Some(payload) = self.open_description(&peer, &event, "offer").await else {
            return;
        };
        self.offered(peer, payload, at).await;
    }

    /// An admitted peer's offer.
    async fn offered(self: Arc<Self>, peer: PublicKey, payload: SignalPayload, at: u64) {
        enum Next {
            Ignore,
            Again(Option<Box<RTCSessionDescription>>),
            Replace(u64),
            Answer,
        }
        let next = {
            let state = self.lock();
            match state.peers.get(&peer) {
                _ if state.connecting.contains(&peer) => Next::Ignore,
                // The offer we answered, again: our answer was lost. Only the
                // same offer: a `soy-rtc/1` peer re-offers under the same id
                // (its nonce) after a failure, with new ICE credentials, and
                // the old answer does not fit it.
                Some(p)
                    if p.signal_id == payload.signal_id
                        && p.offer
                            .as_ref()
                            .is_none_or(|o| *o == offer_identity(&payload.description.sdp)) =>
                {
                    Next::Again(p.answer.clone().map(Box::new))
                }
                // A new offer from a peer we have: it started over.
                Some(p) if at + CLOCK_SKEW >= p.since => Next::Replace(p.conn),
                Some(_) => Next::Ignore,
                None if state.peers.len() >= MAX_PEERS => {
                    tracing::info!("webrtc: offer ignored: session full");
                    Next::Ignore
                }
                None => Next::Answer,
            }
        };
        let stale = match next {
            Next::Ignore => return,
            Next::Again(answer) => {
                if let Some(answer) = answer {
                    self.send_description(peer, &payload.signal_id, &answer, None)
                        .await;
                }
                return;
            }
            Next::Replace(conn) => Some(conn),
            Next::Answer => None,
        };
        if let Some(conn) = stale {
            tracing::info!("webrtc: a peer offered again: replacing its connection");
            self.drop_peer(&peer, Some(conn), None).await;
        }
        self.answer(peer, payload).await;
    }

    async fn answer(self: Arc<Self>, peer: PublicKey, payload: SignalPayload) {
        let identity = offer_identity(&payload.description.sdp);
        let Ok(offer) = RTCSessionDescription::offer(payload.description.sdp) else {
            return;
        };
        let Some(conn) = self.reserve(peer) else {
            return;
        };
        let Some((pc, gathered, mesh)) = self.new_pc(peer, conn).await else {
            self.settle(peer, conn, None);
            return;
        };
        if !self.settle(
            peer,
            conn,
            Some((pc.clone(), payload.signal_id.clone(), mesh)),
        ) {
            return;
        }
        if let Some(p) = self.lock().peers.get_mut(&peer) {
            if p.conn == conn {
                p.offer = Some(identity);
            }
        }
        let failed = |session: Arc<Self>| async move {
            session
                .drop_peer(&peer, Some(conn), Some("ice failed"))
                .await
        };
        if pc.set_remote_description(offer).await.is_err() {
            return failed(self).await;
        }
        let Ok(answer) = pc.create_answer(None).await else {
            return failed(self).await;
        };
        if pc.set_local_description(answer).await.is_err() {
            return failed(self).await;
        }
        self.gathered(gathered).await;
        if let Some(desc) = pc.local_description().await {
            if let Some(p) = self.lock().peers.get_mut(&peer) {
                if p.conn == conn {
                    p.answer = Some(desc.clone());
                }
            }
            self.send_description(peer, &payload.signal_id, &desc, None)
                .await;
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
            self.drop_peer(&peer, Some(conn), Some("ice failed")).await;
        }
    }

    /// Run `dc` for `peer`: report it open, deliver what arrives, and feed it
    /// what the napplet sends, in order.
    fn attach(self: &Arc<Self>, peer: PublicKey, conn: u64, dc: Arc<dyn DataChannel>) {
        let (tx, mut rx) = mpsc::channel::<Payload>(SEND_QUEUE);
        let queued = {
            let mut state = self.lock();
            match state.peers.get_mut(&peer) {
                Some(p) if p.conn == conn => {
                    p.tx = Some(tx);
                    p.queued.clone()
                }
                _ => return,
            }
        };
        let writer = dc.clone();
        tokio::spawn(async move {
            // Waits while the channel holds [`SEND_BUFFER_LIMIT`]: the queue
            // then fills and `send` skips this peer, so memory stays bounded.
            while let Some(payload) = rx.recv().await {
                let size = payload_len(&payload);
                let sent = match payload {
                    Payload::Text(text) => writer.send_text(&text).await,
                    Payload::Bytes(bytes) => writer.send(BytesMut::from(&bytes[..])).await,
                };
                queued.fetch_sub(size, Ordering::SeqCst);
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
                        session.drop_peer(&peer, Some(conn), None).await;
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
        // Candidate entries are named `RTC…IceCandidate_<id>`; the pair
        // names the bare `<id>`.
        let find = |id: &str| {
            report.iter().find_map(|e| match e {
                RTCStatsReportEntry::LocalCandidate(c)
                | RTCStatsReportEntry::RemoteCandidate(c)
                    if c.stats.id == id || c.stats.id.ends_with(&format!("_{id}")) =>
                {
                    Some(c)
                }
                _ => None,
            })
        };
        // With its address: for the debug log only.
        let candidate = |id: &str| {
            find(id).map(|c| {
                format!(
                    "{:?} {}:{}",
                    c.candidate_type,
                    c.address.clone().unwrap_or_default(),
                    c.port
                )
            })
        };
        // Only what kind of path: `mesh`, or the candidate type.
        let kind = |id: &str| {
            find(id).map_or_else(
                || "?".to_string(),
                |c| {
                    let mesh = c
                        .address
                        .as_deref()
                        .and_then(|a| a.parse::<std::net::Ipv6Addr>().ok())
                        .is_some_and(|ip| fips_host::netstack::is_mesh(&ip));
                    if mesh {
                        "mesh".to_string()
                    } else {
                        format!("{:?}", c.candidate_type).to_lowercase()
                    }
                },
            )
        };
        for p in report.iter().filter_map(|e| match e {
            RTCStatsReportEntry::IceCandidatePair(p) if p.current_round_trip_time > 0.0 => Some(p),
            _ => None,
        }) {
            tracing::debug!(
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
            local = %kind(&pair.local_candidate_id),
            remote = %kind(&pair.remote_candidate_id),
            "webrtc: connected"
        );
        tracing::debug!(
            local = candidate(&pair.local_candidate_id)
                .unwrap_or_else(|| pair.local_candidate_id.clone()),
            remote = candidate(&pair.remote_candidate_id)
                .unwrap_or_else(|| pair.remote_candidate_id.clone()),
            "webrtc: connected over"
        );
    }

    /// Forget `peer`: close its connection, and tell the napplet it left
    /// (or, if it never joined and `failed` names why, that it failed). With
    /// `conn`, only if that is still the peer's connection. Its admission
    /// and our reply to its `connect` go too: if it comes back, it asks and
    /// is answered again.
    async fn drop_peer(&self, peer: &PublicKey, conn: Option<u64>, failed: Option<&str>) {
        let gone = {
            let mut state = self.lock();
            let gone = match state.peers.get(peer) {
                Some(p) if conn.is_none_or(|c| c == p.conn) => state.peers.remove(peer),
                _ => None,
            };
            if gone.is_some() {
                state.admitted.remove(peer);
                state.acked.remove(peer);
                state.nonces.remove(peer);
                // `soy_peers` keeps the run: a `soy-rtc/1` peer whose
                // connection failed or timed out offers again from the same
                // run, and must still be recognised. A new run replaces it.
            }
            gone
        };
        let Some(gone) = gone else { return };
        let _ = gone.pc.close().await;
        if gone.joined {
            self.emit(LinkEvent::Left {
                pubkey: peer.to_hex(),
            });
            self.announce_now.notify_one();
        } else if let Some(reason) = failed {
            self.emit(LinkEvent::Failed {
                pubkey: peer.to_hex(),
                reason: reason.into(),
            });
        }
    }

    fn send(&self, payload: Payload) -> Result<(), &'static str> {
        self.send_to_peers(&self.lock(), payload)
    }

    /// [`send`](Self::send), or `None` if the state is held elsewhere.
    fn try_send(&self, payload: Payload) -> Option<Result<(), &'static str>> {
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(self.send_to_peers(&state, payload))
    }

    fn send_to_peers(&self, state: &State, payload: Payload) -> Result<(), &'static str> {
        let size = payload_len(&payload);
        let mut any = false;
        for p in state.peers.values().filter(|p| p.joined) {
            let Some(tx) = &p.tx else { continue };
            // A peer whose path is this far behind is skipped: what it
            // misses on a reliable channel is the napplet's to notice.
            if p.queued.load(Ordering::SeqCst) + size > MAX_QUEUED_BYTES {
                continue;
            }
            p.queued.fetch_add(size, Ordering::SeqCst);
            if tx.try_send(payload.clone()).is_ok() {
                any = true;
            } else {
                p.queued.fetch_sub(size, Ordering::SeqCst);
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
        let (held, asked) = {
            let mut state = self.lock();
            let asked = state.requested.remove(&peer).is_some();
            let held = state.held_offers.remove(&peer);
            if accept {
                state.admitted.insert(peer);
            } else {
                state.admitted.remove(&peer);
                if asked {
                    state.refused.insert(peer);
                }
            }
            (held, asked)
        };
        if !accept {
            // A joined peer turned away later (the napplet, or the runtime
            // past its limits): closed.
            self.drop_peer(&peer, None, None).await;
            // One never admitted was sent nothing but this: that it was
            // turned away. No description, no address.
            if asked {
                let mut tags = self.base_tags("disconnect");
                tags.push(Tag::public_key(peer));
                tags.push(Tag::custom(nostr::TagKind::custom("reason"), ["rejected"]));
                self.publish(tags, String::new()).await;
            }
            return;
        }
        // An offer held too long is stale: its offerer has given up on it.
        // Answered with our presence instead, so it offers anew.
        let now = Timestamp::now().as_secs();
        let held = held.filter(|e| now.abs_diff(e.created_at.as_secs()) <= SIGNAL_MAX_AGE);
        match held {
            Some(event) => {
                let at = event.created_at.as_secs();
                if let Some(payload) = self.open_description(&peer, &event, "offer").await {
                    self.offered(peer, payload, at).await;
                }
            }
            None => self.reach(peer).await,
        }
    }

    async fn close(self: Arc<Self>) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.stop.send(true);
        let (peers, listen) = {
            let mut state = self.lock();
            (state.peers.drain().collect::<Vec<_>>(), state.listen.take())
        };
        drop(listen);
        let mut tags = self.base_tags("disconnect");
        tags.extend(self.named.iter().map(|p| Tag::public_key(*p)));
        for (peer, p) in &peers {
            if !self.named.contains(peer) {
                tags.push(Tag::public_key(*peer));
            }
            // Which connections end: a peer with another session to these
            // keys keeps it.
            tags.push(Tag::custom(
                nostr::TagKind::custom("s"),
                [p.signal_id.as_str()],
            ));
        }
        for (_, p) in peers {
            let _ = p.pc.close().await;
        }
        self.publish(tags, String::new()).await;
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
                let failed = (state == RTCPeerConnectionState::Failed).then_some("ice failed");
                session.drop_peer(&self.peer, Some(self.conn), failed).await;
            }
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        // Only the channel this session is for; anything else is closed.
        let label = dc.label().await.unwrap_or_default();
        let protocol = dc.protocol().await.unwrap_or_default();
        let ours = label == session.spec.channel
            && protocol == session.spec.protocol.clone().unwrap_or_default();
        // A `soy-rtc/1` peer's channel: its label, no protocol.
        let soy = session.lock().soy_peers.contains_key(&self.peer)
            && label == session.soy_channel
            && protocol.is_empty();
        if !ours && !soy {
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

    fn try_send(&self, payload: Payload) -> Option<Result<(), &'static str>> {
        self.0.try_send(payload)
    }

    fn admit(&self, pubkey: &str, accept: bool) {
        let Ok(peer) = PublicKey::from_hex(pubkey) else {
            return;
        };
        if !accept {
            // Removed now: a `send` right after this call must not reach it,
            // while the rest (closing, telling it) runs later.
            if let Some(p) = self.0.lock().peers.get_mut(&peer) {
                p.tx = None;
            }
        }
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

/// What makes an offer that one: its ICE credentials and DTLS fingerprints.
/// A peer that starts over offers new ones.
fn offer_identity(sdp: &str) -> String {
    sdp.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("a=ice-ufrag:") || l.starts_with("a=fingerprint:"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `c` tag: channel and protocol, hashed and cut short.
fn channel_tag(channel: &str, protocol: Option<&str>) -> String {
    let mut h = Sha256::new();
    h.update(channel.as_bytes());
    h.update([0]);
    h.update(protocol.unwrap_or_default().as_bytes());
    hex::encode(&h.finalize()[..8])
}

fn payload_len(payload: &Payload) -> usize {
    match payload {
        Payload::Text(t) => t.len(),
        Payload::Bytes(b) => b.len(),
    }
}

/// A random id for one offer/answer exchange.
fn uuid_like() -> String {
    hex::encode(&Keys::generate().secret_key().as_secret_bytes()[..16])
}

#[cfg(test)]
mod tests;
