//! NAP-WEBRTC — peer data channels (napplet/naps PR #59, `naps/NAP-WEBRTC.md`),
//! with the additions proposed in napplet/naps discussion #149.
//!
//! A napplet names a peer or a room; the runtime does everything else —
//! signaling, keys, SDP, ICE, the data channel — and hands back opaque
//! payloads. Nothing about the network reaches the napplet: no SDP, no
//! candidates, no addresses, not even in `stats`.
//!
//! This module is the napplet-facing half: the wire, its checks, each
//! window's sessions and limits, and the shape of every event. The peer
//! connections themselves sit behind [`WebrtcTransport`], which a host
//! implements (Myco: webrtc-rs, with FIPS as one more ICE path). A runtime
//! without one answers every `open` with `signaling unavailable`.
//!
//! What this module decides, and why:
//!
//! - **Events after the open result.** The transport may report a peer
//!   before `open` has returned. Every event is held until the session's
//!   `webrtc.open.result` has been pushed, so a napplet never sees a
//!   `sessionId` it does not know yet. That is why `open` answers through
//!   the push, not the call's reply.
//! - **Peers are checked twice.** The transport authenticates peers; this
//!   module still drops anything from a key that is not a joined peer of the
//!   session, any peer the scope did not allow, and, under admission, any
//!   peer the napplet did not admit.
//! - **Admission (#149).** With `admission: "napplet"`, a peer arrives as a
//!   `request` event and joins only once the napplet calls `admit`. The
//!   transport must send it nothing — no offer, no candidates — before then.
//!   An admission lasts while the peer is joined: one that leaves asks again.
//!   `admit(pubkey, false)` on a joined peer removes it.
//! - **Whose key.** Signaling is signed with the identity the user presents
//!   to this napplet ([`NapContext::signer`]) only when the napplet holds the
//!   `identity` grant; otherwise, and whenever it asks for `ephemeral`, with
//!   a fresh key per session. `account` without the grant is `policy
//!   denied`. Never the account behind the user's back.
//! - **One window, one set of sessions.** Sessions belong to the window that
//!   opened them and end when it closes.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::dispatch::{NapContext, Outcome};
use crate::nap::neighbor::address;
use crate::seams::{Envelope, RelayLane, Signer};
use crate::session::{NappletIdentity, Session};

pub mod loopback;
#[cfg(test)]
mod tests;

/// Sessions one window may hold open at once.
pub const MAX_SESSIONS_PER_WINDOW: usize = 4;
/// Peers one session may have joined at once.
pub const MAX_PEERS: usize = 8;
/// The largest payload `send` or `sendBytes` takes, in bytes.
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
/// Keys a room scope's `peers` may name.
const MAX_SCOPE_PEERS: usize = 64;
/// Peers waiting for the napplet's answer, per session. More are not asked
/// about: a flood of fresh keys must not become a flood of prompts.
pub const MAX_PENDING_REQUESTS: usize = 16;
/// How long a request waits for the napplet's answer before it is forgotten,
/// so peers that knock and go cannot hold the [`MAX_PENDING_REQUESTS`] places.
/// As long as a signal stays fresh on the transport's side.
pub const REQUEST_TTL: Duration = Duration::from_secs(5 * 60);
/// Signaling relays a napplet may name.
const MAX_SIGNALING_RELAYS: usize = 8;
/// Longest `room`. #149 asks for at least 64 hex characters (derived rooms).
const MAX_ROOM_LEN: usize = 256;
/// Longest `channel` and `protocol`.
const MAX_LABEL_LEN: usize = 128;
/// `stats` at most this often per peer (the spec's ceiling).
const STATS_EVERY: Duration = Duration::from_secs(1);

// The spec's error strings, and #149's.
pub const INVALID_REQUEST: &str = "invalid request";
pub const UNSUPPORTED: &str = "unsupported";
pub const UNSUPPORTED_SCOPE: &str = "unsupported scope";
pub const SIGNALING_UNAVAILABLE: &str = "signaling unavailable";
pub const IDENTITY_UNAVAILABLE: &str = "identity unavailable";
pub const PEER_UNAVAILABLE: &str = "peer unavailable";
pub const SESSION_NOT_FOUND: &str = "session not found";
pub const SESSION_CLOSED: &str = "session closed";
pub const PAYLOAD_TOO_LARGE: &str = "payload too large";
pub const POLICY_DENIED: &str = "policy denied";
pub const SESSION_LIMIT: &str = "session limit reached";

/// Who the napplet wants to reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// One peer, by the key it signals with.
    Direct { pubkey: String },
    /// Everyone who opens the same room, or only `peers` of them.
    Room {
        room: String,
        peers: Option<Vec<String>>,
    },
}

impl Scope {
    fn to_json(&self) -> Value {
        match self {
            Scope::Direct { pubkey } => json!({ "type": "direct", "pubkey": pubkey }),
            Scope::Room { room, peers } => {
                let mut out = json!({ "type": "room", "room": room });
                if let Some(peers) = peers {
                    out["peers"] = json!(peers);
                }
                out
            }
        }
    }

    /// Whether `pubkey` may be a peer of a session with this scope.
    pub fn allows(&self, pubkey: &str) -> bool {
        match self {
            Scope::Direct { pubkey: only } => only == pubkey,
            Scope::Room { peers: None, .. } => true,
            Scope::Room {
                peers: Some(peers), ..
            } => peers.iter().any(|p| p == pubkey),
        }
    }
}

/// Which key signs the session's signaling (#149).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityMode {
    /// The user's Nostr key. Fails with `identity unavailable` without one.
    Account,
    /// A fresh key for this session.
    Ephemeral,
}

impl IdentityMode {
    pub fn as_str(self) -> &'static str {
        match self {
            IdentityMode::Account => "account",
            IdentityMode::Ephemeral => "ephemeral",
        }
    }
}

/// Where signaling goes. #149's `relays`, and Myco's `neighborhood`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Signaling {
    /// Relays to signal on, besides the runtime's own.
    pub relays: Vec<String>,
    /// A `neighborhood:` address of this napplet's: signal only there.
    pub neighborhood: Option<String>,
}

impl Signaling {
    fn to_json(&self) -> Value {
        let mut out = json!({ "relays": self.relays });
        if let Some(n) = &self.neighborhood {
            out["neighborhood"] = json!(n);
        }
        out
    }
}

/// A checked `webrtc.open` request, as the transport receives it.
#[derive(Clone)]
pub struct OpenSpec {
    /// The napplet asking, for policy and for resolving its addresses.
    pub napplet: NappletIdentity,
    /// The identity the user presents to this napplet: what `identity:
    /// "account"` (or no `identity`) signs with. Only ever used for a
    /// napplet holding the `identity` grant: without it, `identity` is
    /// always [`IdentityMode::Ephemeral`] here.
    pub signer: Arc<dyn Signer>,
    /// The window it asked from ([`crate::seams::WorkScope::id`]).
    pub window: u64,
    pub scope: Scope,
    pub channel: String,
    pub protocol: Option<String>,
    pub ordered: bool,
    /// `None` is reliable delivery.
    pub max_retransmits: Option<u32>,
    /// `None` is the runtime's choice.
    pub identity: Option<IdentityMode>,
    /// The napplet admits each peer (#149) before anything reaches it.
    pub napplet_admits: bool,
    pub signaling: Signaling,
}

impl std::fmt::Debug for OpenSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenSpec")
            .field("napplet", &self.napplet)
            .field("window", &self.window)
            .field("scope", &self.scope)
            .field("channel", &self.channel)
            .field("protocol", &self.protocol)
            .field("ordered", &self.ordered)
            .field("max_retransmits", &self.max_retransmits)
            .field("identity", &self.identity)
            .field("napplet_admits", &self.napplet_admits)
            .field("signaling", &self.signaling)
            .finish_non_exhaustive()
    }
}

/// What a transport established for an [`OpenSpec`].
pub struct Opened {
    pub link: Box<dyn WebrtcLink>,
    /// The delivery semantics in force, which may differ from those asked.
    pub ordered: bool,
    pub max_retransmits: Option<u32>,
    /// Where it actually signals (#149).
    pub signaling: Signaling,
    /// Which key it signs with, when it chose.
    pub identity: Option<IdentityMode>,
}

/// One payload, as sent or received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    /// From `send`: serialized JSON.
    Text(String),
    /// From `sendBytes`.
    Bytes(Vec<u8>),
}

/// What a transport reports about a session. Peers are named by the key the
/// transport authenticated during signaling.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkEvent {
    /// A peer asks to join a session that admits through the napplet.
    Request {
        pubkey: String,
        identity: Option<IdentityMode>,
    },
    /// A peer's data channel is open.
    Joined {
        pubkey: String,
        identity: Option<IdentityMode>,
    },
    /// A joined peer left.
    Left { pubkey: String },
    /// A peer could not be connected (#149): `rejected`, `ice failed`, …
    Failed { pubkey: String, reason: String },
    /// A payload from a joined peer.
    Received { from: String, payload: Payload },
    /// Round trip and loss to a peer. No addresses, ever.
    Stats {
        pubkey: String,
        rtt_ms: Option<f64>,
        loss_ratio: Option<f64>,
    },
    /// The whole session ended (#149's reasons: `no peers`, `timeout`, …).
    Closed { reason: Option<String> },
}

/// Where a transport hands a session's events. Callable from any thread.
pub type LinkEvents = Arc<dyn Fn(LinkEvent) + Send + Sync>;

/// One open session, on the transport's side.
pub trait WebrtcLink: Send + Sync {
    /// Send to every joined peer. `peer unavailable` with none.
    fn send(&self, payload: Payload) -> Result<(), &'static str>;
    /// [`send`](Self::send) without waiting on any lock: `None` when it
    /// would have to. For callers on a thread that must not block.
    fn try_send(&self, payload: Payload) -> Option<Result<(), &'static str>> {
        Some(self.send(payload))
    }
    /// Answer a peer's `request`.
    fn admit(&self, pubkey: &str, accept: bool);
    /// End the session: tell the peers, drop the connections.
    fn close(&self, reason: Option<&str>);
}

/// The peer connections behind NAP-WEBRTC.
#[async_trait]
pub trait WebrtcTransport: Send + Sync {
    /// Open a session. `events` may be called before this returns.
    /// Errors are the spec's strings: `signaling unavailable`,
    /// `identity unavailable`, `policy denied`, `unsupported scope`, …
    async fn open(&self, spec: OpenSpec, events: LinkEvents) -> Result<Opened, &'static str>;
}

/// A transport that connects nobody: for hosts and tests without WebRTC.
pub struct NoWebrtc;

#[async_trait]
impl WebrtcTransport for NoWebrtc {
    async fn open(&self, _: OpenSpec, _: LinkEvents) -> Result<Opened, &'static str> {
        Err(SIGNALING_UNAVAILABLE)
    }
}

type Push = Arc<dyn Fn(Envelope) + Send + Sync>;

/// The device's NAP-WEBRTC: one per device, shared by every window.
pub struct Webrtc {
    transport: Arc<dyn WebrtcTransport>,
    windows: Mutex<HashMap<u64, Arc<Window>>>,
}

impl Default for Webrtc {
    fn default() -> Self {
        Self::new(Arc::new(NoWebrtc))
    }
}

impl Webrtc {
    pub fn new(transport: Arc<dyn WebrtcTransport>) -> Self {
        Self {
            transport,
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// The window's sessions, made on first use and ended when the window's
    /// work scope is cancelled.
    fn window(self: &Arc<Self>, session: &Session) -> Option<Arc<Window>> {
        let scope = session.work().session();
        let id = scope.id()?;
        let push = session.streamer()?.push.clone();
        let mut windows = self
            .windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(window) = windows.get(&id) {
            return Some(window.clone());
        }
        let window = Arc::new(Window {
            id,
            push,
            sessions: Mutex::new(HashMap::new()),
        });
        windows.insert(id, window.clone());
        drop(windows);
        let hub: Weak<Webrtc> = Arc::downgrade(self);
        scope.on_cancel(move || {
            if let Some(hub) = hub.upgrade() {
                hub.end_window(id);
            }
        });
        Some(window)
    }

    /// Close every session of `window` now, telling each peer. A host calls
    /// this when it closes the window.
    pub fn end_window(&self, window: u64) {
        let gone = self
            .windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&window);
        if let Some(window) = gone {
            let sessions: Vec<_> = window
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain()
                .collect();
            for (_, live) in sessions {
                live.shut(None);
            }
        }
    }

    /// Close the sessions of `window` that signal in a neighborhood: the
    /// `neighbor` grant they rest on was taken back.
    pub fn end_neighborhood_sessions(&self, window: u64) {
        let Some(window) = self
            .windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&window)
            .cloned()
        else {
            return;
        };
        let gone: Vec<_> = {
            let mut sessions = window
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ids: Vec<String> = sessions
                .iter()
                .filter(|(_, live)| live.in_neighborhood)
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter().filter_map(|id| sessions.remove(id)).collect()
        };
        for live in gone {
            live.shut(None);
        }
    }

    /// Sessions open across every window.
    pub fn open_sessions(&self) -> usize {
        self.windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .map(|w| {
                w.sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len()
            })
            .sum()
    }
}

/// One window's sessions.
struct Window {
    id: u64,
    push: Push,
    sessions: Mutex<HashMap<String, Arc<Live>>>,
}

/// One session, on the napplet's side.
struct Live {
    id: String,
    scope: Scope,
    /// `admission: "napplet"`: only peers it admitted may join.
    napplet_admits: bool,
    /// Signals in a neighborhood (under the `neighbor` grant).
    in_neighborhood: bool,
    push: Push,
    window: Weak<Window>,
    state: Mutex<LiveState>,
}

#[derive(Default)]
struct LiveState {
    /// The open result has been pushed: events go straight out.
    ready: bool,
    /// Events from before that, in order.
    held: Vec<Envelope>,
    open: bool,
    closed: bool,
    link: Option<Arc<dyn WebrtcLink>>,
    /// Joined peers, with when each was last reported in `stats`.
    peers: HashMap<String, Option<Instant>>,
    /// Peers waiting for the napplet to admit them, with when each asked.
    requests: HashMap<String, Instant>,
    /// Peers the napplet admitted, until they leave.
    admitted: HashSet<String>,
    /// Joined peers the napplet removed, until the transport says they left:
    /// already `left` to the napplet, so nothing of theirs is reported.
    removed: HashSet<String>,
}

impl Live {
    fn emit(&self, state: &mut LiveState, event: Value) {
        let frame = Envelope::new("webrtc.event").with_field("event", event);
        if state.ready {
            (self.push)(frame);
        } else {
            state.held.push(frame);
        }
    }

    /// Push the open result, then everything held, in that order.
    fn release(&self, result: Envelope) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (self.push)(result);
        for frame in state.held.drain(..) {
            (self.push)(frame);
        }
        state.ready = true;
    }

    /// End the session from this side: the link is closed, nothing more is
    /// delivered.
    fn shut(&self, reason: Option<&str>) {
        let link = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.closed {
                return;
            }
            state.closed = true;
            state.held.clear();
            state.link.take()
        };
        if let Some(link) = link {
            link.close(reason);
        }
    }

    fn forget(&self) {
        if let Some(window) = self.window.upgrade() {
            window
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.id);
        }
    }

    fn on_event(&self, event: LinkEvent) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return;
        }
        let sid = self.id.as_str();
        match event {
            LinkEvent::Request { pubkey, identity } => {
                if !self.scope.allows(&pubkey)
                    || state.peers.contains_key(&pubkey)
                    || state.admitted.contains(&pubkey)
                    || state.removed.contains(&pubkey)
                {
                    return;
                }
                let now = Instant::now();
                state
                    .requests
                    .retain(|_, asked| now.duration_since(*asked) < REQUEST_TTL);
                if state.requests.contains_key(&pubkey) {
                    return;
                }
                if state.requests.len() >= MAX_PENDING_REQUESTS {
                    // Not asked about; the transport stops at its own cap.
                    return;
                }
                state.requests.insert(pubkey.clone(), now);
                let mut e = json!({ "type": "request", "sessionId": sid, "pubkey": pubkey });
                if let Some(identity) = identity {
                    e["identity"] = json!(identity.as_str());
                }
                self.emit(&mut state, e);
            }
            LinkEvent::Joined { pubkey, identity } => {
                if state.peers.contains_key(&pubkey) {
                    return;
                }
                state.requests.remove(&pubkey);
                let unadmitted = self.napplet_admits && !state.admitted.contains(&pubkey);
                if unadmitted
                    || state.removed.contains(&pubkey)
                    || !self.scope.allows(&pubkey)
                    || state.peers.len() >= MAX_PEERS
                {
                    // Not one this session may have: turned away, unseen.
                    if let Some(link) = state.link.clone() {
                        drop(state);
                        link.admit(&pubkey, false);
                    }
                    return;
                }
                state.peers.insert(pubkey.clone(), None);
                let mut e = json!({
                    "type": "peer", "sessionId": sid, "pubkey": pubkey, "state": "joined"
                });
                if let Some(identity) = identity {
                    e["identity"] = json!(identity.as_str());
                }
                self.emit(&mut state, e);
                if !state.open {
                    state.open = true;
                    self.emit(
                        &mut state,
                        json!({ "type": "state", "sessionId": sid, "state": "open" }),
                    );
                }
            }
            LinkEvent::Left { pubkey } => {
                // A peer that asked and went is no longer waiting.
                state.requests.remove(&pubkey);
                state.admitted.remove(&pubkey);
                state.removed.remove(&pubkey);
                if state.peers.remove(&pubkey).is_some() {
                    self.emit(
                        &mut state,
                        json!({ "type": "peer", "sessionId": sid, "pubkey": pubkey, "state": "left" }),
                    );
                }
            }
            LinkEvent::Failed { pubkey, reason } => {
                if !self.scope.allows(&pubkey) {
                    return;
                }
                if state.removed.remove(&pubkey) {
                    // Already `left` to the napplet.
                    return;
                }
                state.requests.remove(&pubkey);
                state.admitted.remove(&pubkey);
                state.peers.remove(&pubkey);
                self.emit(
                    &mut state,
                    json!({
                        "type": "peer", "sessionId": sid, "pubkey": pubkey,
                        "state": "failed", "reason": reason
                    }),
                );
            }
            LinkEvent::Received { from, payload } => {
                if !state.peers.contains_key(&from) {
                    return;
                }
                let e = match payload {
                    Payload::Text(text) => {
                        if text.len() > MAX_PAYLOAD_BYTES {
                            return;
                        }
                        // Not JSON: not a NAP-WEBRTC payload, dropped.
                        let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                            return;
                        };
                        // `at`: when the runtime handed it on (unix ms, this
                        // device's clock). Myco's, for measuring how long a
                        // message takes from here to the napplet.
                        json!({
                            "type": "message", "sessionId": sid, "from": from,
                            "payload": payload, "at": now_ms()
                        })
                    }
                    Payload::Bytes(bytes) => {
                        if bytes.len() > MAX_PAYLOAD_BYTES {
                            return;
                        }
                        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                        json!({ "type": "bytes", "sessionId": sid, "from": from, "bytes": b64 })
                    }
                };
                self.emit(&mut state, e);
            }
            LinkEvent::Stats {
                pubkey,
                rtt_ms,
                loss_ratio,
            } => {
                let now = Instant::now();
                let Some(last) = state.peers.get_mut(&pubkey) else {
                    return;
                };
                if last.is_some_and(|at| now.duration_since(at) < STATS_EVERY) {
                    return;
                }
                *last = Some(now);
                let mut e = json!({ "type": "stats", "sessionId": sid });
                // The spec: omitted for a direct session.
                if !matches!(self.scope, Scope::Direct { .. }) {
                    e["pubkey"] = json!(pubkey);
                }
                if let Some(rtt) = rtt_ms.filter(|v| v.is_finite() && *v >= 0.0) {
                    e["rttMs"] = json!(rtt.round());
                }
                if let Some(loss) = loss_ratio.filter(|v| v.is_finite()) {
                    e["lossRatio"] = json!(loss.clamp(0.0, 1.0));
                }
                self.emit(&mut state, e);
            }
            LinkEvent::Closed { reason } => {
                state.closed = true;
                state.link = None;
                state.peers.clear();
                state.requests.clear();
                state.admitted.clear();
                state.removed.clear();
                self.emit(
                    &mut state,
                    json!({ "type": "state", "sessionId": sid, "state": "closed" }),
                );
                let mut e = json!({ "type": "closed", "sessionId": sid });
                if let Some(reason) = reason {
                    e["reason"] = json!(reason);
                }
                self.emit(&mut state, e);
                drop(state);
                self.forget();
            }
        }
    }
}

/// Handle an inbound `webrtc.*` message.
pub async fn handle(ctx: &NapContext, session: &Session, message: &Envelope) -> Outcome {
    let reply = match message.action() {
        "open" => return open(ctx, session, message).await,
        "send" => send(ctx, session, message, false),
        "sendBytes" => send(ctx, session, message, true),
        "close" => close(ctx, session, message),
        "admit" => admit(ctx, session, message),
        // `webrtc.event` travels the other way. NIP-5D: silence.
        _ => return Outcome::Ignore,
    };
    Outcome::Reply(vec![reply])
}

fn is_pubkey(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn label(value: Option<&Value>) -> Result<Option<String>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.len() <= MAX_LABEL_LEN => Ok(Some(s.clone())),
        Some(_) => Err(INVALID_REQUEST),
    }
}

fn scope_of(value: Option<&Value>) -> Result<Scope, &'static str> {
    let scope = value.and_then(Value::as_object).ok_or(INVALID_REQUEST)?;
    match scope.get("type").and_then(Value::as_str) {
        Some("direct") => {
            let pubkey = scope
                .get("pubkey")
                .and_then(Value::as_str)
                .ok_or(INVALID_REQUEST)?;
            if !is_pubkey(pubkey) {
                return Err(INVALID_REQUEST);
            }
            Ok(Scope::Direct {
                pubkey: pubkey.to_string(),
            })
        }
        Some("room") => {
            let room = scope
                .get("room")
                .and_then(Value::as_str)
                .ok_or(INVALID_REQUEST)?;
            if room.is_empty() || room.len() > MAX_ROOM_LEN {
                return Err(INVALID_REQUEST);
            }
            let peers = match scope.get("peers") {
                None | Some(Value::Null) => None,
                Some(Value::Array(list)) => {
                    if list.len() > MAX_SCOPE_PEERS {
                        return Err(INVALID_REQUEST);
                    }
                    let mut peers = Vec::new();
                    for p in list {
                        let p = p.as_str().filter(|p| is_pubkey(p)).ok_or(INVALID_REQUEST)?;
                        if !peers.iter().any(|q| q == p) {
                            peers.push(p.to_string());
                        }
                    }
                    // An empty list is "nobody": the spec reads it as no filter.
                    (!peers.is_empty()).then_some(peers)
                }
                Some(_) => return Err(INVALID_REQUEST),
            };
            Ok(Scope::Room {
                room: room.to_string(),
                peers,
            })
        }
        Some(_) => Err(UNSUPPORTED_SCOPE),
        None => Err(INVALID_REQUEST),
    }
}

fn signaling_of(value: Option<&Value>, session: &Session) -> Result<Signaling, &'static str> {
    let empty = Map::new();
    let signaling = match value {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(o)) => o,
        Some(_) => return Err(INVALID_REQUEST),
    };
    let mut relays = Vec::new();
    match signaling.get("relays") {
        None | Some(Value::Null) => {}
        Some(Value::Array(list)) => {
            for url in list {
                let url = url.as_str().ok_or(INVALID_REQUEST)?;
                // A hint the runtime would not dial is dropped, not refused:
                // the result says what was used.
                if let Ok(RelayLane::Internet { url }) = super::outbox::validate_relay_url(url) {
                    if !relays.contains(&url) && relays.len() < MAX_SIGNALING_RELAYS {
                        relays.push(url);
                    }
                }
            }
        }
        Some(_) => return Err(INVALID_REQUEST),
    }
    let neighborhood = match signaling.get("neighborhood") {
        None | Some(Value::Null) => None,
        Some(Value::String(addr)) => {
            if !address::is_address(addr) {
                return Err(INVALID_REQUEST);
            }
            // An address is used under the `neighbor` grant too, as in every
            // other NAP that carries one.
            if !session.is_granted("neighbor") {
                return Err(POLICY_DENIED);
            }
            Some(addr.clone())
        }
        Some(_) => return Err(INVALID_REQUEST),
    };
    Ok(Signaling {
        relays,
        neighborhood,
    })
}

fn spec_of(
    ctx: &NapContext,
    session: &Session,
    window: u64,
    request: &Value,
) -> Result<OpenSpec, &'static str> {
    let request = request.as_object().ok_or(INVALID_REQUEST)?;
    let scope = scope_of(request.get("scope"))?;
    let channel = label(request.get("channel"))?.unwrap_or_else(|| "default".to_string());
    let protocol = label(request.get("protocol"))?;
    let ordered = match request.get("ordered") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(INVALID_REQUEST),
    };
    let max_retransmits = match request.get("maxRetransmits") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(INVALID_REQUEST)?,
        ),
    };
    // The user's key signs only for a napplet that may know it: the
    // `identity` grant. Without it, no `identity` is a fresh key and
    // `account` is refused.
    let may_know = session.is_granted("identity");
    let identity = match request.get("identity").map(Value::as_str) {
        None if may_know => None,
        None => Some(IdentityMode::Ephemeral),
        Some(Some("account")) if may_know => Some(IdentityMode::Account),
        Some(Some("account")) => return Err(POLICY_DENIED),
        Some(Some("ephemeral")) => Some(IdentityMode::Ephemeral),
        Some(_) => return Err(INVALID_REQUEST),
    };
    let napplet_admits = match request.get("admission").map(Value::as_str) {
        None => false,
        Some(Some("napplet")) => true,
        Some(Some("shell")) => false,
        Some(_) => return Err(INVALID_REQUEST),
    };
    Ok(OpenSpec {
        napplet: session.identity().clone(),
        signer: ctx.signer.clone(),
        window,
        scope,
        channel,
        protocol,
        ordered,
        max_retransmits,
        identity,
        napplet_admits,
        signaling: signaling_of(request.get("signaling"), session)?,
    })
}

async fn open(ctx: &NapContext, session: &Session, message: &Envelope) -> Outcome {
    let refuse = |e: &str| Outcome::Reply(vec![message.to_error(e)]);
    let hub = &ctx.webrtc;
    // Events need a way to the napplet outside any reply.
    let Some(window) = hub.window(session) else {
        return refuse(UNSUPPORTED);
    };
    let spec = match spec_of(
        ctx,
        session,
        window.id,
        message.field("request").unwrap_or(&Value::Null),
    ) {
        Ok(spec) => spec,
        Err(e) => return refuse(e),
    };
    let id = new_session_id();
    let live = Arc::new(Live {
        id: id.clone(),
        scope: spec.scope.clone(),
        napplet_admits: spec.napplet_admits,
        in_neighborhood: spec.signaling.neighborhood.is_some(),
        push: window.push.clone(),
        window: Arc::downgrade(&window),
        state: Mutex::new(LiveState::default()),
    });
    {
        let mut sessions = window
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sessions.len() >= MAX_SESSIONS_PER_WINDOW {
            return refuse(SESSION_LIMIT);
        }
        sessions.insert(id.clone(), live.clone());
    }
    let weak = Arc::downgrade(&live);
    let events: LinkEvents = Arc::new(move |event| {
        if let Some(live) = weak.upgrade() {
            live.on_event(event);
        }
    });
    let scope_json = spec.scope.to_json();
    let (channel, protocol) = (spec.channel.clone(), spec.protocol.clone());
    let opened = match hub.transport.open(spec, events).await {
        Ok(opened) => opened,
        Err(e) => {
            live.shut(None);
            live.forget();
            return refuse(e);
        }
    };
    let link: Arc<dyn WebrtcLink> = Arc::from(opened.link);
    {
        let mut state = live
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            // The window closed, or the transport gave up, while opening.
            drop(state);
            link.close(None);
            live.forget();
            return refuse(SESSION_CLOSED);
        }
        state.link = Some(link);
    }
    let mut result = json!({
        "id": id,
        "scope": scope_json,
        "channel": channel,
        "state": "connecting",
        "ordered": opened.ordered,
        "maxPayloadBytes": MAX_PAYLOAD_BYTES,
        "signaling": opened.signaling.to_json(),
    });
    if let Some(protocol) = protocol {
        result["protocol"] = json!(protocol);
    }
    if let Some(n) = opened.max_retransmits {
        result["maxRetransmits"] = json!(n);
    }
    if let Some(identity) = opened.identity {
        result["identity"] = json!(identity.as_str());
    }
    {
        let state = live
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.open {
            result["state"] = json!("open");
        }
    }
    live.release(message.to_result().with_field("session", result));
    Outcome::Reply(Vec::new())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Unique on this device. Only ever looked up inside the window that opened
/// it, so it needs no secrecy.
fn new_session_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "webrtc-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// How a call takes this module's locks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// Waits for them, as every call off the window's main thread does.
    Block,
    /// Only tries them: the caller must never block.
    Never,
}

/// `mutex`, locked, or `None` when `wait` is [`Wait::Never`] and it is held.
fn lock<T>(mutex: &Mutex<T>, wait: Wait) -> Option<std::sync::MutexGuard<'_, T>> {
    match wait {
        Wait::Block => Some(
            mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        ),
        Wait::Never => match mutex.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        },
    }
}

/// Why a call could not finish.
enum Busy {
    /// A lock was held and the caller would not wait.
    Wait,
    /// The spec's error.
    Error(&'static str),
}

impl From<&'static str> for Busy {
    fn from(e: &'static str) -> Self {
        Busy::Error(e)
    }
}

/// The window's session named in `message`, or the spec's error.
fn find(
    ctx: &NapContext,
    session: &Session,
    message: &Envelope,
    wait: Wait,
) -> Result<Arc<Live>, Busy> {
    let id = message
        .field("sessionId")
        .and_then(Value::as_str)
        .ok_or(INVALID_REQUEST)?;
    let window_id = session.work().session().id().ok_or(SESSION_NOT_FOUND)?;
    let window = lock(&ctx.webrtc.windows, wait)
        .ok_or(Busy::Wait)?
        .get(&window_id)
        .cloned()
        .ok_or(SESSION_NOT_FOUND)?;
    let live = lock(&window.sessions, wait)
        .ok_or(Busy::Wait)?
        .get(id)
        .cloned()
        .ok_or(SESSION_NOT_FOUND)?;
    Ok(live)
}

/// Answer `webrtc.send` / `webrtc.sendBytes` without blocking, for a caller
/// on a thread that must not wait (a window's main thread): `None` when the
/// message is not a send, or answering it would mean waiting for a lock.
/// The same checks as [`crate::dispatch`] runs, then the same send.
pub fn send_now(ctx: &NapContext, session: &Session, message: &Envelope) -> Option<Envelope> {
    if message.is_result() || message.domain() != "webrtc" {
        return None;
    }
    let bytes = match message.action() {
        "send" => false,
        "sendBytes" => true,
        _ => return None,
    };
    // Anything the full path would refuse or log goes that way.
    if !session.implements("webrtc") || !session.is_established() || !session.is_granted("webrtc") {
        return None;
    }
    match send_with(ctx, session, message, bytes, Wait::Never) {
        Ok(reply) => Some(reply),
        Err(Busy::Wait) => None,
        Err(Busy::Error(e)) => Some(message.to_error(e)),
    }
}

fn send(ctx: &NapContext, session: &Session, message: &Envelope, bytes: bool) -> Envelope {
    match send_with(ctx, session, message, bytes, Wait::Block) {
        Ok(reply) => reply,
        Err(Busy::Error(e)) => message.to_error(e),
        // Blocking calls always get their locks.
        Err(Busy::Wait) => message.to_error(PEER_UNAVAILABLE),
    }
}

fn send_with(
    ctx: &NapContext,
    session: &Session,
    message: &Envelope,
    bytes: bool,
    wait: Wait,
) -> Result<Envelope, Busy> {
    let live = find(ctx, session, message, wait)?;
    let payload = if bytes {
        let text = message
            .field("bytes")
            .and_then(Value::as_str)
            .ok_or(INVALID_REQUEST)?;
        // Too long to be at most the limit once decoded: refused unread.
        if text.len() > MAX_PAYLOAD_BYTES.div_ceil(3) * 4 {
            return Err(PAYLOAD_TOO_LARGE.into());
        }
        Payload::Bytes(canonical_base64(text).ok_or(INVALID_REQUEST)?)
    } else {
        let value = message.field("payload").ok_or(INVALID_REQUEST)?;
        Payload::Text(json_within(value, MAX_PAYLOAD_BYTES).ok_or(PAYLOAD_TOO_LARGE)?)
    };
    let size = match &payload {
        Payload::Text(t) => t.len(),
        Payload::Bytes(b) => b.len(),
    };
    if size > MAX_PAYLOAD_BYTES {
        return Err(PAYLOAD_TOO_LARGE.into());
    }
    let link = {
        let state = lock(&live.state, wait).ok_or(Busy::Wait)?;
        if state.closed {
            return Err(SESSION_CLOSED.into());
        }
        if state.peers.is_empty() {
            return Err(PEER_UNAVAILABLE.into());
        }
        state.link.clone()
    };
    let link = link.ok_or(PEER_UNAVAILABLE)?;
    let sent = match wait {
        Wait::Block => link.send(payload),
        Wait::Never => link.try_send(payload).ok_or(Busy::Wait)?,
    };
    match sent {
        Ok(()) => Ok(message.to_result()),
        Err(e) => Err(e.into()),
    }
}

/// `value` serialized, or `None` once it runs past `limit` bytes: a large
/// payload is refused without being written out whole.
fn json_within(value: &Value, limit: usize) -> Option<String> {
    struct Capped {
        out: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Capped {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.out.len() + buf.len() > self.limit {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut capped = Capped {
        out: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut capped, value).ok()?;
    String::from_utf8(capped.out).ok()
}

/// RFC 4648 §4 bytes, or `None` for anything not in canonical form: the
/// standard alphabet, `=` padding, zero pad bits, nothing else.
fn canonical_base64(text: &str) -> Option<Vec<u8>> {
    let engine = base64::engine::general_purpose::STANDARD;
    let raw = engine.decode(text).ok()?;
    (engine.encode(&raw) == text).then_some(raw)
}

/// The session `message` names, waiting for locks: for calls off the
/// window's main thread.
fn find_blocking(
    ctx: &NapContext,
    session: &Session,
    message: &Envelope,
) -> Result<Arc<Live>, &'static str> {
    match find(ctx, session, message, Wait::Block) {
        Ok(live) => Ok(live),
        Err(Busy::Error(e)) => Err(e),
        Err(Busy::Wait) => Err(SESSION_NOT_FOUND),
    }
}

fn close(ctx: &NapContext, session: &Session, message: &Envelope) -> Envelope {
    let live = match find_blocking(ctx, session, message) {
        Ok(live) => live,
        Err(e) => return message.to_error(e),
    };
    let reason = message.field("reason").and_then(Value::as_str);
    live.shut(reason);
    live.forget();
    message.to_result()
}

fn admit(ctx: &NapContext, session: &Session, message: &Envelope) -> Envelope {
    let live = match find_blocking(ctx, session, message) {
        Ok(live) => live,
        Err(e) => return message.to_error(e),
    };
    let Some(pubkey) = message.field("pubkey").and_then(Value::as_str) else {
        return message.to_error(INVALID_REQUEST);
    };
    let Some(accept) = message.field("accept").and_then(Value::as_bool) else {
        return message.to_error(INVALID_REQUEST);
    };
    let link = {
        let mut state = live
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return message.to_error(SESSION_CLOSED);
        }
        let asked = state.requests.remove(pubkey);
        if asked.is_some_and(|at| at.elapsed() < REQUEST_TTL) {
            if accept {
                state.admitted.insert(pubkey.to_string());
            }
        } else if !accept && state.peers.remove(pubkey).is_some() {
            // Turning away a joined peer removes it now: nothing more is sent
            // to it or delivered from it, whenever the transport lets go.
            state.admitted.remove(pubkey);
            state.removed.insert(pubkey.to_string());
            let sid = live.id.as_str();
            live.emit(
                &mut state,
                json!({ "type": "peer", "sessionId": sid, "pubkey": pubkey, "state": "left" }),
            );
        } else {
            return message.to_error(PEER_UNAVAILABLE);
        }
        state.link.clone()
    };
    if let Some(link) = link {
        link.admit(pubkey, accept);
    }
    message.to_result()
}
