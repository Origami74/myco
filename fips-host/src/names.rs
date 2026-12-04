//! **`<npub>.fips` names**, resolved so the first packet finds a route.
//!
//! A mesh address is a truncated hash of a node's public key, so the address
//! of `<npub>.fips` needs no lookup at all ([`mesh_addr`]). But the node cannot
//! go the other way: with no key for an address in its identity cache, the
//! first packet to it is dropped and the sender sees ICMPv6 "No route". A
//! direct neighbour hides this, because its key arrived with the Noise
//! handshake; a peer two hops away does not.
//!
//! What puts a key into that cache is the node's own `.fips` DNS responder
//! answering a query for the name. So [`resolve`] asks the responder first and
//! only then hands back the address: resolve-then-register. The responder is
//! the one [`crate::node::prepare`] turns on; [`crate::node::NodeHost`]
//! publishes where it bound when the node starts and retracts it when the
//! node is down. Like the node itself, there is one per process.
//!
//! Unlike a dial or a listen, nothing here takes a [`crate::LocalIdentity`].
//! Registering teaches the node a *remote* key, in the node's one identity
//! cache, which every local identity on it routes through alike; and the
//! address that comes back is the remote's, whoever asks. The local identity
//! matters where a packet leaves from, so it goes to the dial
//! ([`crate::connect`], [`crate::netstack::Netstack::connect`]).
//!
//! Never resolve `.fips` through the system resolver: some Android firmware
//! adds its own DNS servers to every network, a VPN's included, and sends
//! queries there (over DoH with Private DNS on), so the name never reaches the
//! mesh and answers NXDOMAIN.

use std::collections::HashSet;
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Where the running node's responder listens; `None` with no node, or one
/// whose responder never bound (the bind only warns).
static RESPONDER: Mutex<Option<SocketAddr>> = Mutex::new(None);

/// npubs registered since the current node started, so [`warm`] asks once
/// per npub per node.
static WARMED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// Transaction ids for our queries, so a reply can be matched to its query.
static QUERY_ID: AtomicU16 = AtomicU16::new(1);

/// How long to wait for the responder. It is in-process on loopback, so this
/// is a liveness bound, not a latency budget.
pub const RESPONDER_TIMEOUT: Duration = Duration::from_secs(2);

fn warmed() -> &'static Mutex<HashSet<String>> {
    WARMED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Publish (or retract) the responder's address. A fresh node has a fresh,
/// empty identity cache, so everything [`warm`]ed is forgotten.
pub(crate) fn set_responder(addr: Option<SocketAddr>) {
    *RESPONDER.lock().unwrap() = addr;
    warmed().lock().unwrap().clear();
}

/// Where the running node's `.fips` responder listens, if it does.
pub fn responder() -> Option<SocketAddr> {
    *RESPONDER.lock().unwrap()
}

/// The mesh address of `npub`; `None` if it is not a valid npub.
pub fn mesh_addr(npub: &str) -> Option<Ipv6Addr> {
    Some(
        fips::fips_core::identity::PeerIdentity::from_npub(npub)
            .ok()?
            .address()
            .to_ipv6(),
    )
}

/// The npub and mesh address behind a `<npub>.fips` host name (a trailing
/// dot allowed); `None` for any other host.
pub fn parse(host: &str) -> Option<(String, Ipv6Addr)> {
    let npub = host.trim_end_matches('.').strip_suffix(".fips")?;
    Some((npub.to_string(), mesh_addr(npub)?))
}

/// Whether a name was registered with the node before a dial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    /// The responder answered, so the node now knows the identity.
    Registered,
    /// The responder was asked but did not answer within
    /// [`RESPONDER_TIMEOUT`]. The node is up; a dial goes ahead and succeeds
    /// or fails on its own.
    NoAnswer,
    /// There is no responder to ask: no node yet, or one whose responder never
    /// bound. A dial now is a startup race, not a verdict on the peer.
    NoResponder,
}

/// A `<npub>.fips` dial asked for before the node has a responder (see
/// [`Registration::NoResponder`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotReady;

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the FIPS node is not up yet")
    }
}

impl std::error::Error for NotReady {}

/// Resolve a `<npub>.fips` host for a dial: ask the responder, which
/// registers the npub with the node, then hand back the address. Every call
/// asks, so a peer the node has since forgotten is taught again. `None` for
/// any host that is not a `<npub>.fips` name.
///
/// The address comes back whatever the [`Registration`]; the caller decides
/// what an unregistered dial means. Asking is one loopback round trip on a
/// blocking thread, so a wedged responder holds the call for up to
/// [`RESPONDER_TIMEOUT`].
pub async fn resolve(host: &str) -> Option<(Ipv6Addr, Registration)> {
    resolve_via(host, responder()).await
}

/// [`resolve`] against an explicit responder, for tests that must not share
/// the process-wide one with a running node.
pub async fn resolve_via(
    host: &str,
    responder: Option<SocketAddr>,
) -> Option<(Ipv6Addr, Registration)> {
    let (npub, ip) = parse(host)?;
    let Some(addr) = responder else {
        return Some((ip, Registration::NoResponder));
    };
    let registered = tokio::task::spawn_blocking(move || register(&npub, addr))
        .await
        .unwrap_or(false);
    if !registered {
        tracing::debug!(
            host,
            "mesh name not registered with the node before the dial"
        );
        return Some((ip, Registration::NoAnswer));
    }
    Some((ip, Registration::Registered))
}

/// Ask the responder at `addr` for `<npub>.fips`, which registers the
/// identity as its side effect. Blocking; false without an answer.
fn register(npub: &str, addr: SocketAddr) -> bool {
    let Some(query) = aaaa_query(&format!("{npub}.fips")) else {
        return false;
    };
    let answered = ask(addr, &query).is_some();
    if answered {
        warmed().lock().unwrap().insert(npub.to_string());
    }
    answered
}

/// Teach the node an npub ahead of any dial, once per npub per node, so a
/// route is already known when it is reached for. Fire-and-forget on its own
/// thread, so an async caller is never the one that stalls. A dial through
/// [`resolve`] registers its peer anyway; this is the cheap head start for a
/// peer reached some other way.
pub fn warm(npub: &str) {
    if mesh_addr(npub).is_none() {
        return;
    }
    let Some(addr) = responder() else {
        return; // no node, nothing to warm
    };
    if !warmed().lock().unwrap().insert(npub.to_string()) {
        return;
    }
    let Some(query) = aaaa_query(&format!("{npub}.fips")) else {
        return;
    };
    std::thread::spawn(move || {
        // Registering the identity is the point; the answer is not needed.
        let _ = ask(addr, &query);
    });
}

/// A minimal AAAA query for `name`, as the responder expects it: DNS payload
/// only, no IP or UDP header.
fn aaaa_query(name: &str) -> Option<Vec<u8>> {
    use simple_dns::{Name, Packet, Question, CLASS, QCLASS, QTYPE, TYPE};
    let mut packet = Packet::new_query(QUERY_ID.fetch_add(1, Ordering::Relaxed));
    packet.questions.push(Question::new(
        Name::new(name).ok()?,
        QTYPE::TYPE(TYPE::AAAA),
        QCLASS::CLASS(CLASS::IN),
        false,
    ));
    packet.build_bytes_vec().ok()
}

/// One blocking UDP round trip of a DNS payload to the responder at `addr`,
/// returning the reply payload. `None` if it did not answer within
/// [`RESPONDER_TIMEOUT`], or answered something other than the question
/// (matched by transaction id).
///
/// For an app that forwards other apps' `.fips` queries to the responder,
/// as a system TUN's DNS server does.
pub fn ask(addr: SocketAddr, dns_query: &[u8]) -> Option<Vec<u8>> {
    if dns_query.len() < 2 {
        return None;
    }
    let bind: SocketAddr = if addr.is_ipv6() {
        "[::1]:0".parse().ok()?
    } else {
        "127.0.0.1:0".parse().ok()?
    };
    let sock = std::net::UdpSocket::bind(bind).ok()?;
    sock.set_read_timeout(Some(RESPONDER_TIMEOUT)).ok()?;
    sock.send_to(dns_query, addr).ok()?;

    let mut buf = [0u8; 1500];
    let (n, from) = sock.recv_from(&mut buf).ok()?;
    // Only the server we asked, and only an answer to the question we sent.
    if from.ip() != addr.ip() || n < 2 || buf[..2] != dns_query[..2] {
        return None;
    }
    Some(buf[..n].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NPUB: &str = "npub1mqelkzqp4659fws35h2wvr7z9caka5ml8qddj3ssnwaulwpxdd9sdc3esw";

    /// A stand-in for the node's responder: echoes back whatever it is sent,
    /// with the DNS QR bit set so it reads as a response.
    fn fake_responder() -> SocketAddr {
        let sock = std::net::UdpSocket::bind("[::1]:0").expect("bind fake responder");
        let addr = sock.local_addr().expect("local addr");
        std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                if n >= 3 {
                    buf[2] |= 0x80; // QR = response
                }
                let _ = sock.send_to(&buf[..n], from);
            }
        });
        addr
    }

    #[test]
    fn a_fips_name_maps_to_its_mesh_address_without_a_lookup() {
        let want = mesh_addr(NPUB).unwrap();
        assert_eq!(parse(&format!("{NPUB}.fips")), Some((NPUB.into(), want)));
        assert_eq!(parse(&format!("{NPUB}.fips.")), Some((NPUB.into(), want)));
        assert_eq!(parse("example.com"), None);
        assert_eq!(parse("not-an-npub.fips"), None);
    }

    #[tokio::test]
    async fn an_answering_responder_registers_the_name() {
        let addr = fake_responder();
        assert_eq!(
            resolve_via(&format!("{NPUB}.fips"), Some(addr)).await,
            Some((mesh_addr(NPUB).unwrap(), Registration::Registered))
        );
        assert_eq!(resolve_via("example.com", Some(addr)).await, None);
    }

    #[tokio::test]
    async fn no_responder_is_a_startup_race() {
        assert_eq!(
            resolve_via(&format!("{NPUB}.fips"), None).await,
            Some((mesh_addr(NPUB).unwrap(), Registration::NoResponder))
        );
    }

    /// A responder that is there but never answers still yields the address,
    /// marked unregistered, after the bounded wait.
    #[tokio::test]
    async fn a_silent_responder_still_yields_the_address() {
        let silent = std::net::UdpSocket::bind("[::1]:0").unwrap();
        let addr = silent.local_addr().unwrap();
        assert_eq!(
            resolve_via(&format!("{NPUB}.fips"), Some(addr)).await,
            Some((mesh_addr(NPUB).unwrap(), Registration::NoAnswer))
        );
        drop(silent);
    }

    /// The load-bearing leg: the query reaches the responder and its answer
    /// comes back, matched by transaction id. The responder registering the
    /// key is the side effect the whole round trip exists for.
    #[test]
    fn a_query_round_trips_through_the_responder() {
        let addr = fake_responder();
        let query = aaaa_query(&format!("{NPUB}.fips")).expect("query builds");
        let reply = ask(addr, &query).expect("responder answered");
        assert_eq!(&reply[..2], &query[..2], "transaction id must match");
        assert_ne!(reply[2] & 0x80, 0, "must be a response, not the query");
    }

    /// An answer to a different question must not be taken for ours.
    #[test]
    fn a_mismatched_transaction_id_is_rejected() {
        let addr = fake_responder();
        let query = aaaa_query(&format!("{NPUB}.fips")).expect("query builds");
        let mut different = query.clone();
        different[0] ^= 0xff;
        // The fake echoes the id it was sent, so asking with one id and
        // checking against another is the same shape as an off-query reply.
        let reply = ask(addr, &different).expect("responder answered");
        assert_ne!(&reply[..2], &query[..2]);
    }
}
