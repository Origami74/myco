//! An in-process [`WebrtcTransport`]: sessions opened against one
//! [`LoopbackNet`] connect to each other with no network at all.
//!
//! For tests and the desktop harness. Each [`LoopbackNet::transport`] is one
//! "device" with its own key; two windows on one device, or two devices on
//! one net, meet the way they would over real signaling:
//!
//! - a **room** meets every session in the same room with the same channel,
//!   protocol and delivery semantics (the spec's rendezvous), within each
//!   side's `peers`;
//! - a **direct** session meets the session that is direct to it, with the
//!   same channel, protocol and semantics.
//!
//! A side that admits through the napplet gets a `request` and its peer gets
//! nothing until `admit` says yes. Refused, the peer gets `failed` with
//! reason `rejected`. Payloads arrive in order and are never lost, whatever
//! was asked: this is a test network, not a lossy one.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;

use super::{
    IdentityMode, LinkEvent, LinkEvents, OpenSpec, Opened, Payload, Scope, WebrtcLink,
    WebrtcTransport, PEER_UNAVAILABLE,
};

/// The shared "network".
#[derive(Default)]
pub struct LoopbackNet {
    state: Mutex<Net>,
}

#[derive(Default)]
struct Net {
    next: u64,
    endpoints: HashMap<u64, Endpoint>,
    /// Pairs that met: `(low id, high id)`.
    pairs: HashMap<(u64, u64), Pair>,
}

struct Endpoint {
    pubkey: String,
    spec: OpenSpec,
    events: LinkEvents,
}

#[derive(Default)]
struct Pair {
    /// Each side's yes, when that side admits through the napplet.
    low_ok: bool,
    high_ok: bool,
    joined: bool,
}

/// Events to fire once the net's lock is released: a handler may call back
/// into the net.
type Outbox = Vec<(LinkEvents, LinkEvent)>;

fn fire(out: Outbox) {
    for (events, event) in out {
        events(event);
    }
}

fn key(a: u64, b: u64) -> (u64, u64) {
    (a.min(b), a.max(b))
}

/// Whether two sessions are open to each other.
fn meets(a: &Endpoint, b: &Endpoint) -> bool {
    if a.pubkey == b.pubkey {
        // One key never connects to itself.
        return false;
    }
    let same = a.spec.channel == b.spec.channel
        && a.spec.protocol == b.spec.protocol
        && a.spec.ordered == b.spec.ordered
        && a.spec.max_retransmits == b.spec.max_retransmits;
    if !same {
        return false;
    }
    match (&a.spec.scope, &b.spec.scope) {
        (Scope::Direct { pubkey: pa }, Scope::Direct { pubkey: pb }) => {
            *pa == b.pubkey && *pb == a.pubkey
        }
        (Scope::Room { room: ra, .. }, Scope::Room { room: rb, .. }) => {
            ra == rb && a.spec.scope.allows(&b.pubkey) && b.spec.scope.allows(&a.pubkey)
        }
        _ => false,
    }
}

impl LoopbackNet {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A device on this net, signaling as `pubkey`. The net lives as long
    /// as any of its devices does.
    pub fn transport(self: &Arc<Self>, pubkey: impl Into<String>) -> Arc<LoopbackTransport> {
        Arc::new(LoopbackTransport {
            net: self.clone(),
            pubkey: pubkey.into(),
        })
    }

    /// Sessions open on the net.
    pub fn sessions(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .endpoints
            .len()
    }

    /// Join `pair` if both sides have said yes.
    fn maybe_join(net: &mut Net, k: (u64, u64), out: &mut Outbox) {
        let (Some(low), Some(high)) = (net.endpoints.get(&k.0), net.endpoints.get(&k.1)) else {
            return;
        };
        let Some(pair) = net.pairs.get_mut(&k) else {
            return;
        };
        if pair.joined || !pair.low_ok || !pair.high_ok {
            return;
        }
        pair.joined = true;
        let identity = |e: &Endpoint| Some(e.spec.identity.unwrap_or(IdentityMode::Account));
        out.push((
            low.events.clone(),
            LinkEvent::Joined {
                pubkey: high.pubkey.clone(),
                identity: identity(high),
            },
        ));
        out.push((
            high.events.clone(),
            LinkEvent::Joined {
                pubkey: low.pubkey.clone(),
                identity: identity(low),
            },
        ));
    }

    fn open(&self, pubkey: &str, spec: OpenSpec, events: LinkEvents) -> u64 {
        let mut out = Outbox::new();
        let id = {
            let mut net = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            net.next += 1;
            let id = net.next;
            let me = Endpoint {
                pubkey: pubkey.to_string(),
                spec,
                events,
            };
            let others: Vec<u64> = net
                .endpoints
                .iter()
                .filter(|(_, other)| meets(&me, other))
                .map(|(oid, _)| *oid)
                .collect();
            net.endpoints.insert(id, me);
            for other in others {
                let k = key(id, other);
                let mut pair = Pair::default();
                for side in [k.0, k.1] {
                    let other_side = if side == k.0 { k.1 } else { k.0 };
                    let (Some(ep), Some(peer)) =
                        (net.endpoints.get(&side), net.endpoints.get(&other_side))
                    else {
                        continue;
                    };
                    let ok = !ep.spec.napplet_admits;
                    if side == k.0 {
                        pair.low_ok = ok;
                    } else {
                        pair.high_ok = ok;
                    }
                    if !ok {
                        out.push((
                            ep.events.clone(),
                            LinkEvent::Request {
                                pubkey: peer.pubkey.clone(),
                                identity: Some(peer.spec.identity.unwrap_or(IdentityMode::Account)),
                            },
                        ));
                    }
                }
                net.pairs.insert(k, pair);
                Self::maybe_join(&mut net, k, &mut out);
            }
            id
        };
        fire(out);
        id
    }

    fn send(&self, from: u64, payload: Payload) -> Result<(), &'static str> {
        let out: Outbox = {
            let net = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(me) = net.endpoints.get(&from) else {
                return Err(PEER_UNAVAILABLE);
            };
            net.pairs
                .iter()
                .filter(|(k, pair)| pair.joined && (k.0 == from || k.1 == from))
                .filter_map(|(k, _)| net.endpoints.get(&if k.0 == from { k.1 } else { k.0 }))
                .map(|peer| {
                    (
                        peer.events.clone(),
                        LinkEvent::Received {
                            from: me.pubkey.clone(),
                            payload: payload.clone(),
                        },
                    )
                })
                .collect()
        };
        if out.is_empty() {
            return Err(PEER_UNAVAILABLE);
        }
        fire(out);
        Ok(())
    }

    fn admit(&self, by: u64, pubkey: &str, accept: bool) {
        let mut out = Outbox::new();
        {
            let mut net = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target = net
                .pairs
                .keys()
                .copied()
                .filter(|k| k.0 == by || k.1 == by)
                .find(|k| {
                    let other = if k.0 == by { k.1 } else { k.0 };
                    net.endpoints
                        .get(&other)
                        .is_some_and(|e| e.pubkey == pubkey)
                });
            let Some(k) = target else { return };
            let other = if k.0 == by { k.1 } else { k.0 };
            if accept {
                let Some(pair) = net.pairs.get_mut(&k) else {
                    return;
                };
                if k.0 == by {
                    pair.low_ok = true;
                } else {
                    pair.high_ok = true;
                }
                Self::maybe_join(&mut net, k, &mut out);
            } else {
                let Some(pair) = net.pairs.remove(&k) else {
                    return;
                };
                let (Some(me), Some(peer)) = (net.endpoints.get(&by), net.endpoints.get(&other))
                else {
                    return;
                };
                let me = me.pubkey.clone();
                // A refusal after joining is a goodbye; before, a rejection.
                let event = if pair.joined {
                    LinkEvent::Left { pubkey: me }
                } else {
                    LinkEvent::Failed {
                        pubkey: me,
                        reason: "rejected".into(),
                    }
                };
                out.push((peer.events.clone(), event));
            }
        }
        fire(out);
    }

    fn close(&self, id: u64) {
        let mut out = Outbox::new();
        {
            let mut net = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(me) = net.endpoints.remove(&id) else {
                return;
            };
            let gone: Vec<((u64, u64), Pair)> = {
                let ks: Vec<_> = net
                    .pairs
                    .keys()
                    .copied()
                    .filter(|k| k.0 == id || k.1 == id)
                    .collect();
                ks.into_iter()
                    .filter_map(|k| net.pairs.remove(&k).map(|pair| (k, pair)))
                    .collect()
            };
            let mut told = HashSet::new();
            for (k, pair) in gone {
                let other = if k.0 == id { k.1 } else { k.0 };
                if let Some(peer) = net.endpoints.get(&other) {
                    if pair.joined && told.insert(other) {
                        out.push((
                            peer.events.clone(),
                            LinkEvent::Left {
                                pubkey: me.pubkey.clone(),
                            },
                        ));
                    }
                }
            }
        }
        fire(out);
    }
}

/// One device on a [`LoopbackNet`].
pub struct LoopbackTransport {
    net: Arc<LoopbackNet>,
    pubkey: String,
}

#[async_trait]
impl WebrtcTransport for LoopbackTransport {
    async fn open(&self, spec: OpenSpec, events: LinkEvents) -> Result<Opened, &'static str> {
        let net = &self.net;
        let ordered = spec.ordered;
        let max_retransmits = spec.max_retransmits;
        let signaling = spec.signaling.clone();
        let identity = Some(spec.identity.unwrap_or(IdentityMode::Account));
        let id = net.open(&self.pubkey, spec, events);
        Ok(Opened {
            link: Box::new(LoopbackLink {
                net: Arc::downgrade(net),
                id,
            }),
            ordered,
            max_retransmits,
            signaling,
            identity,
        })
    }
}

struct LoopbackLink {
    net: Weak<LoopbackNet>,
    id: u64,
}

impl WebrtcLink for LoopbackLink {
    fn send(&self, payload: Payload) -> Result<(), &'static str> {
        self.net
            .upgrade()
            .ok_or(PEER_UNAVAILABLE)?
            .send(self.id, payload)
    }

    fn admit(&self, pubkey: &str, accept: bool) {
        if let Some(net) = self.net.upgrade() {
            net.admit(self.id, pubkey, accept);
        }
    }

    fn close(&self, _reason: Option<&str>) {
        if let Some(net) = self.net.upgrade() {
            net.close(self.id);
        }
    }
}
