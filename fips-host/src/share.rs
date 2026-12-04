//! **Sharing one node between apps**, with no VPN in either.
//!
//! One app on the device runs the node (the *owner*); other apps (its
//! *clients*) use it instead of starting their own. Each client gets a packet
//! pipe, a Unix socketpair carrying one IPv6 packet per message, and runs its
//! own [`crate::netstack::Netstack`] on it, exactly as the owner runs one on
//! the node's app-owned TUN. Neither app takes the platform's VPN slot.
//!
//! - [`Hub`] (owner) — multiplexes the clients' pipes onto the node, beside
//!   the owner's own netstack and the system TUN ([`crate::tun::Bridge`]
//!   offers it each inbound packet its netstack does not claim).
//! - [`Client`] (client) — a netstack over a pipe, plus the [`Control`]
//!   channel to the owner for names, ports and status.
//! - [`Request`] / [`Response`] / [`Grant`] — the control messages, as plain
//!   enums and as JSON ([`Request::to_json`] and friends), so Android's Binder,
//!   a socket or a direct call can carry them alike.
//!
//! ## One identity, ports by allocation
//!
//! Today every client shares the node's identity: its npub and mesh address.
//! So the owner divides the port space:
//!
//! - **A block for dials.** Each client is given one fixed-size block of
//!   ports ([`ShareConfig::block`]) out of [`ShareConfig::pool`], and its
//!   netstack takes its dials' local ports (and random UDP ports) from that
//!   block alone.
//! - **Ports to listen on, by request** ([`Request::Listen`]): from
//!   [`ShareConfig::listen`], at most [`ShareConfig::max_listen`] per client,
//!   never one in [`ShareConfig::reserved`], never one the owner's own stack
//!   holds, never one another client holds.
//! - **Released when the client goes**: its pipe closing, or
//!   [`ClientHandle::disconnect`].
//!
//! The pool and the listen range sit below the kernel's ephemeral range
//! (32768–60999), which the system TUN's apps dial from on the same address,
//! and below the owner's netstack's (61001–65535).
//!
//! Every call still takes a [`crate::LocalIdentity`], and flows are matched on
//! the destination address as well as the port. When fips gives each app an
//! identity of its own, a client's grant names that identity and the hub
//! matches its address; the API and the packet path stay as they are.
//!
//! ## What the owner enforces
//!
//! - **Outbound, per packet:** the source address is the shared identity's,
//!   and the source port is in the client's block or one of its listen ports.
//!   Otherwise it is dropped ([`Hub::rejected`]). Only TCP, UDP and ICMPv6
//!   echo requests leave; the destination must be on the mesh (`fd00::/8`).
//! - **Inbound, per client:** a stateful firewall ([`crate::tun::Firewall`])
//!   with the client's listen ports allowlisted. Replies to flows the client
//!   opened, and ICMPv6 errors about them, pass; nothing else does.
//! - **Names** are resolved by the owner ([`Request::Resolve`]), which
//!   registers the npub with the node first ([`crate::names`]). A client
//!   never needs a system resolver.
//! - **Queues are bounded.** Each client has [`ShareConfig::queue`] packets
//!   waiting for it; past that its packets are dropped ([`Hub::overflowed`]).
//!   A client that stops reading slows nobody else.
//!
//! The owner sees every packet a client sends or receives. A client is as
//! trusted as the permission that let it bind the owner's service.

use std::future::Future;
use std::io;
use std::net::Ipv6Addr;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::control::{PeerView, Status};
use crate::LocalIdentity;

mod client;
mod hub;
pub mod pipe;

pub use client::Client;
pub use hub::{Attached, ClientHandle, Hub, Resolver, ShareConfig};

/// A boxed future, for the object-safe [`Control`] and [`Resolver`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the owner gives a client when it attaches: the identity its sockets
/// act for, and its ports. The pipe travels beside it (an fd).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    /// Who the client is on the mesh. Today the node's own identity.
    pub identity: LocalIdentity,
    /// The client's ports for dials and random UDP binds.
    pub block: RangeInclusive<u16>,
    /// Ports the client may listen on, granted so far.
    pub listen: Vec<u16>,
}

/// A client's request to the owner, over whatever carries [`Control`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// The mesh address of `npub`, registered with the node so the first
    /// packet finds a route.
    Resolve { npub: String },
    /// May the client listen on `port` (TCP and UDP)?
    Listen { port: u16 },
    /// The client no longer listens on `port`.
    Unlisten { port: u16 },
    /// The node's status.
    Status,
}

/// The owner's answer to a [`Request`].
#[derive(Clone, Debug, PartialEq)]
pub enum Response {
    Resolved {
        addr: Ipv6Addr,
        /// Whether the node's responder answered, so the node now knows the
        /// identity. A dial goes ahead either way.
        registered: bool,
    },
    Listening {
        port: u16,
    },
    Unlistened {
        port: u16,
    },
    Status(Status),
    Error {
        kind: io::ErrorKind,
        message: String,
    },
}

impl Response {
    fn error(kind: io::ErrorKind, message: impl Into<String>) -> Self {
        Self::Error {
            kind,
            message: message.into(),
        }
    }

    /// The response as a `Result`: an [`Response::Error`] becomes the error.
    pub fn into_result(self) -> io::Result<Self> {
        match self {
            Self::Error { kind, message } => Err(io::Error::new(kind, message)),
            other => Ok(other),
        }
    }
}

/// The client's way to the owner. Implemented in process by
/// [`ClientHandle`]; across apps by whatever carries the JSON forms (on
/// Android, the owner's bound service).
pub trait Control: Send + Sync + 'static {
    fn call(&self, request: Request) -> BoxFuture<'_, io::Result<Response>>;
}

fn bad(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("share: {what}"))
}

fn parse(json: &str) -> io::Result<Value> {
    serde_json::from_str(json).map_err(bad)
}

fn u16_of(v: &Value, key: &str) -> io::Result<u16> {
    v.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| bad(format!("missing {key}")))
}

fn str_of<'a>(v: &'a Value, key: &str) -> io::Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad(format!("missing {key}")))
}

fn ms_since(t: Option<Instant>) -> Value {
    t.map_or(Value::Null, |t| json!(t.elapsed().as_millis() as u64))
}

fn instant_ago(v: &Value) -> Option<Instant> {
    Instant::now().checked_sub(Duration::from_millis(v.as_u64()?))
}

/// io::ErrorKind by a stable name, for the wire.
fn kind_name(kind: io::ErrorKind) -> &'static str {
    use io::ErrorKind::*;
    match kind {
        InvalidInput => "invalid_input",
        NotConnected => "not_connected",
        AddrInUse => "addr_in_use",
        AddrNotAvailable => "addr_not_available",
        PermissionDenied => "permission_denied",
        OutOfMemory => "out_of_memory",
        _ => "other",
    }
}

fn kind_of(name: &str) -> io::ErrorKind {
    use io::ErrorKind::*;
    match name {
        "invalid_input" => InvalidInput,
        "not_connected" => NotConnected,
        "addr_in_use" => AddrInUse,
        "addr_not_available" => AddrNotAvailable,
        "permission_denied" => PermissionDenied,
        "out_of_memory" => OutOfMemory,
        _ => Other,
    }
}

impl Grant {
    pub fn to_json(&self) -> String {
        json!({
            "npub": self.identity.npub(),
            "addr": self.identity.addr().to_string(),
            "block": [self.block.start(), self.block.end()],
            "listen": self.listen,
        })
        .to_string()
    }

    pub fn from_json(json: &str) -> io::Result<Self> {
        let v = parse(json)?;
        let addr: Ipv6Addr = str_of(&v, "addr")?.parse().map_err(bad)?;
        let block = v
            .get("block")
            .and_then(Value::as_array)
            .filter(|b| b.len() == 2)
            .and_then(|b| Some((b[0].as_u64()?, b[1].as_u64()?)))
            .and_then(|(s, e)| Some(u16::try_from(s).ok()?..=u16::try_from(e).ok()?))
            .ok_or_else(|| bad("missing block"))?;
        let listen = v
            .get("listen")
            .and_then(Value::as_array)
            .map(|ports| {
                ports
                    .iter()
                    .filter_map(|p| u16::try_from(p.as_u64()?).ok())
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            identity: LocalIdentity::from_parts(str_of(&v, "npub")?, addr),
            block,
            listen,
        })
    }
}

impl Request {
    pub fn to_json(&self) -> String {
        match self {
            Self::Resolve { npub } => json!({"op": "resolve", "npub": npub}),
            Self::Listen { port } => json!({"op": "listen", "port": port}),
            Self::Unlisten { port } => json!({"op": "unlisten", "port": port}),
            Self::Status => json!({"op": "status"}),
        }
        .to_string()
    }

    pub fn from_json(json: &str) -> io::Result<Self> {
        let v = parse(json)?;
        Ok(match str_of(&v, "op")? {
            "resolve" => Self::Resolve {
                npub: str_of(&v, "npub")?.to_string(),
            },
            "listen" => Self::Listen {
                port: u16_of(&v, "port")?,
            },
            "unlisten" => Self::Unlisten {
                port: u16_of(&v, "port")?,
            },
            "status" => Self::Status,
            other => return Err(bad(format!("unknown op {other}"))),
        })
    }
}

impl Response {
    pub fn to_json(&self) -> String {
        match self {
            Self::Resolved { addr, registered } => {
                json!({"ok": "resolved", "addr": addr.to_string(), "registered": registered})
            }
            Self::Listening { port } => json!({"ok": "listening", "port": port}),
            Self::Unlistened { port } => json!({"ok": "unlistened", "port": port}),
            Self::Status(status) => json!({
                "ok": "status",
                "peers": status.peers.iter().map(|p| json!({
                    "npub": p.npub,
                    "node_addr": p.node_addr_hex,
                    "connected": p.connected,
                    "transport": p.transport,
                    "srtt_ms": p.srtt_ms,
                    "display_name": p.display_name,
                    "last_seen_ms": p.last_seen_ms,
                    "authenticated_at_ms": p.authenticated_at_ms,
                    "transport_addr": p.transport_addr,
                })).collect::<Vec<_>>(),
                "read_ms_ago": ms_since(status.read_at),
                "asked_ms_ago": ms_since(status.asked_at),
                "read_error": status.error,
                "consecutive_failures": status.consecutive_failures,
            }),
            Self::Error { kind, message } => {
                json!({"error": kind_name(*kind), "message": message})
            }
        }
        .to_string()
    }

    pub fn from_json(json: &str) -> io::Result<Self> {
        let v = parse(json)?;
        if let Some(kind) = v.get("error").and_then(Value::as_str) {
            return Ok(Self::error(
                kind_of(kind),
                v.get("message").and_then(Value::as_str).unwrap_or_default(),
            ));
        }
        Ok(match str_of(&v, "ok")? {
            "resolved" => Self::Resolved {
                addr: str_of(&v, "addr")?.parse().map_err(bad)?,
                registered: v.get("registered").and_then(Value::as_bool) == Some(true),
            },
            "listening" => Self::Listening {
                port: u16_of(&v, "port")?,
            },
            "unlistened" => Self::Unlistened {
                port: u16_of(&v, "port")?,
            },
            "status" => Self::Status(Status {
                peers: v
                    .get("peers")
                    .and_then(Value::as_array)
                    .map(|peers| {
                        peers
                            .iter()
                            .map(|p| PeerView {
                                npub: p["npub"].as_str().unwrap_or_default().into(),
                                node_addr_hex: p["node_addr"].as_str().unwrap_or_default().into(),
                                connected: p["connected"].as_bool().unwrap_or(false),
                                transport: p["transport"].as_str().unwrap_or_default().into(),
                                srtt_ms: p["srtt_ms"].as_f64(),
                                display_name: p["display_name"].as_str().unwrap_or_default().into(),
                                last_seen_ms: p["last_seen_ms"].as_u64().unwrap_or(0),
                                authenticated_at_ms: p["authenticated_at_ms"].as_u64().unwrap_or(0),
                                transport_addr: p["transport_addr"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .into(),
                                // Per-path detail stays with the owner.
                                paths: Vec::new(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                read_at: instant_ago(&v["read_ms_ago"]),
                asked_at: instant_ago(&v["asked_ms_ago"]),
                error: v["read_error"].as_str().map(str::to_string),
                consecutive_failures: v["consecutive_failures"].as_u64().unwrap_or(0) as u32,
            }),
            other => return Err(bad(format!("unknown answer {other}"))),
        })
    }
}

/// A [`Control`] over any string-in, string-out call: the JSON forms of
/// [`Request`] and [`Response`]. For a client whose platform carries the
/// owner's service as strings (Android's Binder through JNI).
pub struct JsonControl<F>(pub F);

impl<F, Fut> Control for JsonControl<F>
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<String>> + Send + 'static,
{
    fn call(&self, request: Request) -> BoxFuture<'_, io::Result<Response>> {
        let answer = (self.0)(request.to_json());
        Box::pin(async move { Response::from_json(&answer.await?) })
    }
}

impl<C: Control + ?Sized> Control for Arc<C> {
    fn call(&self, request: Request) -> BoxFuture<'_, io::Result<Response>> {
        (**self).call(request)
    }
}

#[cfg(test)]
mod tests;
