//! System-wide `.fips` DNS on the phone.
//!
//! The Android `VpnService` advertises [`SENTINEL_STR`] (`fd00::53`) as the DNS
//! server for every app on the tunnel. Because that address is inside the routed
//! `fd00::/8` range but is **not** the node's own TUN address, the OS resolver's
//! query packets are handed to the app-owned-TUN pump instead of being delivered
//! locally. [`handle_query`] recognises those packets in the app→mesh path and
//! synthesises a reply, so any app can resolve `<npub>.fips` (and, via a host map
//! later, aliases) to a mesh `fd00::` address — without a real DNS server socket.
//!
//! Resolution itself is **not** done here. The node runs its own `.fips`
//! responder ([`fips_host::names`]); this module lifts the DNS payload out of
//! the packet, sends it there, and splices the answer back into a reply
//! packet. Answering a `<npub>.fips` query is what puts the peer's public key
//! into the node's identity cache, so the first packet to the name finds a
//! route.
//!
//! Because the sentinel is the *only* resolver the tunnel advertises, this
//! module owns every name the device looks up, not just mesh ones: non-`.fips`
//! queries are relayed to a real resolver and their replies injected back into
//! the TUN. Advertising the real resolvers alongside the sentinel instead does
//! not work — the OS may send a `.fips` query to any server in the list, and a
//! real one denies it authoritatively, so mesh names would resolve or not
//! depending on which server happened to be picked.
//!
//! Myco's own dials resolve `.fips` in process, through
//! [`fips_host::names::resolve`] or [`mesh_literal_url`], never through the
//! system resolver.

use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use fips::ipv6tun::tcp_mss::recalculate_l4_checksum;
pub use fips_host::names::NotReady;
use fips_host::names::Registration;

/// `url` with a `<npub>.fips` host replaced by its mesh address, registered
/// with the node first ([`fips_host::names::resolve`]); unchanged when the
/// host is anything else. [`NotReady`] when the host is a mesh name but the
/// node has no responder to register it with yet.
pub async fn mesh_literal_url(url: &str) -> Result<String, NotReady> {
    mesh_literal_url_via(url, fips_host::names::responder()).await
}

/// [`mesh_literal_url`] against an explicit responder.
pub(crate) async fn mesh_literal_url_via(
    url: &str,
    responder: Option<SocketAddr>,
) -> Result<String, NotReady> {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return Ok(url.to_string());
    };
    let Some(host) = parsed.host_str().map(str::to_string) else {
        return Ok(url.to_string());
    };
    let Some((ip, registration)) = fips_host::names::resolve_via(&host, responder).await else {
        return Ok(url.to_string());
    };
    if registration == Registration::NoResponder {
        return Err(NotReady);
    }
    if parsed.set_host(Some(&format!("[{ip}]"))).is_err() {
        return Ok(url.to_string());
    }
    Ok(parsed.to_string())
}

/// The sentinel DNS-server address, `fd00::53`. Chosen inside the routed
/// `fd00::/8` prefix but astronomically unlikely to collide with an
/// npub-derived node address (those fill the whole 128 bits from a hash).
const SENTINEL: [u8; 16] = [0xfd, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x53];

/// String form used by the Kotlin VPN builder's `addDnsServer`. Its only
/// consumer is on the other side of the FFI, so nothing in Rust reads it.
#[allow(dead_code)]
pub const SENTINEL_STR: &str = "fd00::53";

const IPV6_HEADER_LEN: usize = 40;
const UDP_HEADER_LEN: usize = 8;
const NEXT_HEADER_UDP: u8 = 17;
const DNS_PORT: u16 = 53;

/// What [`handle_query`] did with a packet.
pub enum Dns {
    /// Ours, and now in flight to a resolver — the node's own `.fips` responder
    /// or a real upstream one. The reply is delivered later through
    /// [`crate::tun_bridge::push_local`]; the caller must consume the packet
    /// regardless, because it must not reach the mesh either way.
    Forwarded,
    /// Not a DNS query to the sentinel — forward it into the mesh unchanged.
    NotOurs,
}

/// Handle a packet the TUN pump read, if it is a UDP DNS query to
/// `[fd00::53]:53`. `.fips` names go to the node's own responder; everything
/// else is relayed to a real resolver (see [`set_upstream`]), because the
/// sentinel is the tunnel's *only* advertised server — anything we decline here
/// would simply fail to resolve on the device.
///
/// Both paths are asynchronous now. `.fips` used to be answered inline, from
/// the public key alone; it is a round trip to the responder instead, so the
/// route-warming side effect happens where the identity cache actually lives.
pub fn handle_query(packet: &[u8]) -> Dns {
    match parse_query(packet) {
        Some((src_addr, src_port, dns_query)) => {
            if is_fips_name(dns_query) {
                forward_to_responder(src_addr, src_port, dns_query);
            } else {
                forward_upstream(src_addr, src_port, dns_query);
            }
            Dns::Forwarded
        }
        None => Dns::NotOurs,
    }
}

/// Split a TUN packet into `(querier addr, querier port, DNS payload)` if it is
/// a UDP DNS query addressed to `[fd00::53]:53`. `None` for anything else.
fn parse_query(packet: &[u8]) -> Option<(&[u8], u16, &[u8])> {
    // IPv6 only, single UDP header (no extension headers — mesh DNS has none).
    if packet.len() < IPV6_HEADER_LEN + UDP_HEADER_LEN {
        return None;
    }
    if packet[0] >> 4 != 6 || packet[6] != NEXT_HEADER_UDP {
        return None;
    }
    if packet[24..40] != SENTINEL {
        return None;
    }
    let payload_len = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    if payload_len < UDP_HEADER_LEN || IPV6_HEADER_LEN + payload_len > packet.len() {
        return None;
    }
    if u16::from_be_bytes([packet[42], packet[43]]) != DNS_PORT {
        return None;
    }
    let src_port = u16::from_be_bytes([packet[40], packet[41]]);
    let dns_query = &packet[IPV6_HEADER_LEN + UDP_HEADER_LEN..IPV6_HEADER_LEN + payload_len];
    Some((&packet[8..24], src_port, dns_query))
}

/// Send a `.fips` query to the node's own responder and inject its answer back
/// into the TUN.
///
/// Runs on its own thread for the same reason [`forward_upstream`] does: the
/// caller is the TUN read loop, and blocking it would stall every other packet
/// on the device. Mesh DNS volume is low enough that a thread per outstanding
/// query is cheaper than the machinery to avoid one.
///
/// A dropped query is a query the OS resolver retries. With no responder
/// published — the node is stopped, or its bind failed — nothing is sent and
/// the name simply does not resolve, which is the honest outcome: answering it
/// here would resolve the name while leaving the node unable to reach it.
fn forward_to_responder(src_addr: &[u8], src_port: u16, dns_query: &[u8]) {
    let Some(addr) = fips_host::names::responder() else {
        return;
    };
    let mut querier = [0u8; 16];
    querier.copy_from_slice(src_addr);
    let query = dns_query.to_vec();

    std::thread::spawn(move || {
        if let Some(reply) = fips_host::names::ask(addr, &query) {
            crate::tun_bridge::push_local(build_reply(&querier, src_port, &reply));
        }
    });
}

/// Real resolvers to relay non-`.fips` queries to, set by the platform from the
/// underlying network's DNS servers (see the Android `MycoVpnService`).
static UPSTREAM: OnceLock<Mutex<Vec<SocketAddr>>> = OnceLock::new();

fn upstream() -> &'static Mutex<Vec<SocketAddr>> {
    UPSTREAM.get_or_init(|| Mutex::new(Vec::new()))
}

/// Install the upstream resolvers. Replaces any previous set — the platform
/// re-supplies these whenever the underlying network changes.
pub fn set_upstream(servers: Vec<SocketAddr>) {
    *upstream().lock().unwrap() = servers;
}

/// How long to wait for an upstream resolver before giving up on a query. The
/// OS resolver has its own, longer timeout, so a lost query costs a retry
/// rather than a hang.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(4);

/// Relay a non-`.fips` query to a real resolver and inject the reply into the
/// TUN when it comes back.
///
/// Runs on its own thread: the caller is the TUN read loop, and blocking it
/// would stall every other packet on the device. DNS volume is low enough that
/// a thread per outstanding query is cheaper than the machinery to avoid it.
///
/// The socket is deliberately plain: the tunnel routes no IPv4 and claims IPv6
/// only when the network underneath has none, so a query to an IPv4 resolver
/// leaves via the real network without needing to be `protect()`ed.
fn forward_upstream(src_addr: &[u8], src_port: u16, dns_query: &[u8]) {
    let mut querier = [0u8; 16];
    querier.copy_from_slice(src_addr);
    // With the SOCKS exit on, ask through it: the exit is the phone's way out,
    // and the tunnel now claims the routes these sockets would take.
    if let Some(proxy) = crate::socks_exit::proxy() {
        let query = dns_query.to_vec();
        std::thread::spawn(move || {
            if let Some(reply) = crate::socks_exit::dns_over_tcp(&proxy, &query) {
                if reply.len() >= 2 && reply[..2] == query[..2] {
                    crate::tun_bridge::push_local(build_reply(&querier, src_port, &reply));
                }
            }
        });
        return;
    }
    let servers = upstream().lock().unwrap().clone();
    if servers.is_empty() {
        return; // nothing to relay to; the querier will time out and retry
    }
    let query = dns_query.to_vec();

    // Every server at once, first answer wins. Asked in turn, one resolver
    // that never answers — a roaming SIM's carrier DNS, unreachable over the
    // Wi-Fi the query leaves by — cost the full timeout before the next was
    // tried, and two of them outlasted the OS resolver: every name on the
    // phone failed to resolve.
    std::thread::spawn(move || {
        let Ok(sock) = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)) else {
            return;
        };
        let sent: Vec<SocketAddr> = servers
            .into_iter()
            .filter(|server| sock.send_to(&query, server).is_ok())
            .collect();
        if sent.is_empty() {
            return;
        }
        let deadline = std::time::Instant::now() + UPSTREAM_TIMEOUT;
        let mut buf = [0u8; 1500];
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || sock.set_read_timeout(Some(left)).is_err() {
                return;
            }
            match sock.recv_from(&mut buf) {
                // Only a reply from a server we asked, with the query's
                // transaction id.
                Ok((n, from))
                    if sent.iter().any(|s| s.ip() == from.ip())
                        && n >= 2
                        && buf[..2] == query[..2] =>
                {
                    crate::tun_bridge::push_local(build_reply(&querier, src_port, &buf[..n]));
                    return;
                }
                Ok(_) => continue,
                Err(_) => return,
            }
        }
    });
}

/// Walk the QNAME in `dns_query` (wire format, labels after the 12-byte
/// header). Returns the offset just past the terminating zero label, plus
/// whether the name's last label is `fips` (case-insensitive).
fn scan_qname(dns_query: &[u8]) -> Option<(usize, bool)> {
    let mut i = 12; // skip the fixed header
    let mut last = Vec::new();
    loop {
        let len = *dns_query.get(i)? as usize;
        if len == 0 {
            return Some((i + 1, last.eq_ignore_ascii_case(b"fips")));
        }
        // Compression pointers never appear in a question's QNAME.
        if len > 63 {
            return None;
        }
        last = dns_query.get(i + 1..i + 1 + len)?.to_vec();
        i += 1 + len;
    }
}

/// True if the query asks for a name under the `.fips` pseudo-TLD.
fn is_fips_name(dns_query: &[u8]) -> bool {
    scan_qname(dns_query)
        .map(|(_, is_fips)| is_fips)
        .unwrap_or(false)
}

/// Assemble the response IPv6/UDP packet: swap the query's src/dst and ports,
/// carry the DNS reply as the UDP payload, and fix lengths + checksum.
fn build_reply(orig_src_addr: &[u8], orig_src_port: u16, dns_reply: &[u8]) -> Vec<u8> {
    let udp_len = UDP_HEADER_LEN + dns_reply.len();
    let mut pkt = vec![0u8; IPV6_HEADER_LEN + udp_len];

    // IPv6 header: version 6, our sentinel as source, the querier as destination.
    pkt[0] = 0x60;
    pkt[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes()); // payload length
    pkt[6] = NEXT_HEADER_UDP;
    pkt[7] = 64; // hop limit
    pkt[8..24].copy_from_slice(&SENTINEL);
    pkt[24..40].copy_from_slice(orig_src_addr);

    // UDP header: from :53 back to the querier's port.
    pkt[40..42].copy_from_slice(&DNS_PORT.to_be_bytes());
    pkt[42..44].copy_from_slice(&orig_src_port.to_be_bytes());
    pkt[44..46].copy_from_slice(&(udp_len as u16).to_be_bytes());
    // checksum left zero, recomputed below.
    pkt[IPV6_HEADER_LEN + UDP_HEADER_LEN..].copy_from_slice(dns_reply);

    recalculate_l4_checksum(&mut pkt);
    pkt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some_npub() -> String {
        use nostr::ToBech32;
        nostr::Keys::generate().public_key().to_bech32().unwrap()
    }

    /// With a responder that answers, a `.fips` host is rewritten to its mesh
    /// address and every other URL passes through untouched.
    #[tokio::test]
    async fn mesh_literal_url_rewrites_only_fips_hosts() {
        let responder = Some(fake_responder());
        let npub = some_npub();
        let ip = fips_host::names::mesh_addr(&npub).unwrap();
        assert_eq!(
            mesh_literal_url_via(&format!("ws://{npub}.fips:4870"), responder).await,
            Ok(format!("ws://[{ip}]:4870/"))
        );
        assert_eq!(
            mesh_literal_url_via(&format!("http://{npub}.fips:4873/abc?x=1"), responder).await,
            Ok(format!("http://[{ip}]:4873/abc?x=1"))
        );
        assert_eq!(
            mesh_literal_url_via("wss://relay.example/", responder).await,
            Ok("wss://relay.example/".into())
        );
        assert_eq!(
            mesh_literal_url_via("not a url", responder).await,
            Ok("not a url".into())
        );
    }

    /// Before the node has a responder a `.fips` dial is not ready — the
    /// signal a caller uses to leave the peer's backoff alone. Other
    /// hosts don't need the node and pass through.
    #[tokio::test]
    async fn a_fips_dial_without_a_responder_is_not_ready() {
        let npub = some_npub();
        assert_eq!(
            fips_host::names::resolve_via(&format!("{npub}.fips"), None)
                .await
                .map(|(_, r)| r),
            Some(Registration::NoResponder)
        );
        assert_eq!(
            mesh_literal_url_via(&format!("ws://{npub}.fips:4870"), None).await,
            Err(NotReady)
        );
        assert_eq!(
            mesh_literal_url_via("wss://relay.example/", None).await,
            Ok("wss://relay.example/".into())
        );
    }

    /// Build a minimal IPv6/UDP DNS query packet for `qname` to `[fd00::53]:53`.
    fn make_query(qname: &str, dst: [u8; 16]) -> Vec<u8> {
        use simple_dns::{Name, Packet, Question, QCLASS, QTYPE, TYPE};
        let mut q = Packet::new_query(0x1234);
        q.questions.push(Question::new(
            Name::new_unchecked(qname),
            QTYPE::TYPE(TYPE::AAAA),
            QCLASS::CLASS(simple_dns::CLASS::IN),
            false,
        ));
        let dns = q.build_bytes_vec().unwrap();
        let udp_len = UDP_HEADER_LEN + dns.len();
        let mut pkt = vec![0u8; IPV6_HEADER_LEN + udp_len];
        pkt[0] = 0x60;
        pkt[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
        pkt[6] = NEXT_HEADER_UDP;
        pkt[7] = 64;
        // src = some client addr, dst = sentinel
        pkt[8..24].copy_from_slice(&[0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        pkt[24..40].copy_from_slice(&dst);
        pkt[40..42].copy_from_slice(&40000u16.to_be_bytes()); // src port
        pkt[42..44].copy_from_slice(&DNS_PORT.to_be_bytes()); // dst port 53
        pkt[44..46].copy_from_slice(&(udp_len as u16).to_be_bytes());
        pkt[IPV6_HEADER_LEN + UDP_HEADER_LEN..].copy_from_slice(&dns);
        pkt
    }

    const NPUB: &str = "npub1mqelkzqp4659fws35h2wvr7z9caka5ml8qddj3ssnwaulwpxdd9sdc3esw";

    /// A stand-in for the node's built-in responder: echoes back whatever it is
    /// sent, with the DNS QR bit set so it reads as a response. Returns the
    /// address it bound to.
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

    /// A `.fips` query is consumed here whatever happens next — never handed to
    /// the mesh, and never answered locally. Answering it locally would give
    /// the caller an address the node has no key for, which is the "No route"
    /// failure this whole indirection exists to avoid. No responder is
    /// published in tests, so this exercises the no-responder path too.
    #[test]
    fn a_fips_query_is_consumed_but_not_answered_locally() {
        let pkt = make_query(&format!("{NPUB}.fips"), SENTINEL);
        assert!(
            matches!(handle_query(&pkt), Dns::Forwarded),
            "a .fips query is ours, so it must never reach the mesh"
        );
    }

    /// The reply packet assembly is unchanged and still owned here: the
    /// responder returns a DNS payload, not an IPv6 packet.
    #[test]
    fn reply_packets_are_addressed_back_to_the_querier() {
        let pkt = make_query(&format!("{NPUB}.fips"), SENTINEL);
        let reply = build_reply(&pkt[8..24], 40000, b"\x12\x34payload");

        assert_eq!(reply[0] >> 4, 6);
        assert_eq!(reply[6], NEXT_HEADER_UDP);
        assert_eq!(&reply[8..24], &SENTINEL); // src = sentinel
        assert_eq!(&reply[24..40], &pkt[8..24]); // dst = original client
        assert_eq!(u16::from_be_bytes([reply[40], reply[41]]), DNS_PORT);
        assert_eq!(u16::from_be_bytes([reply[42], reply[43]]), 40000);
        assert_eq!(
            &reply[IPV6_HEADER_LEN + UDP_HEADER_LEN..],
            b"\x12\x34payload"
        );
    }

    #[test]
    fn non_fips_name_is_relayed_not_answered() {
        // We are the tunnel's only resolver, so a non-`.fips` name must be
        // relayed to a real one rather than answered (or denied) here —
        // denying it would leave the device able to resolve nothing else.
        let pkt = make_query("google.com", SENTINEL);
        assert!(
            matches!(handle_query(&pkt), Dns::Forwarded),
            "non-.fips must be relayed upstream"
        );
    }

    #[test]
    fn ignores_wrong_destination() {
        // Same query but to a non-sentinel address → not ours, forward to mesh.
        let other = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9];
        let pkt = make_query(&format!("{NPUB}.fips"), other);
        assert!(matches!(handle_query(&pkt), Dns::NotOurs));
    }

    #[test]
    fn ignores_non_dns_udp() {
        let mut pkt = make_query("whatever.fips", SENTINEL);
        // Change dst port away from 53.
        pkt[42..44].copy_from_slice(&4870u16.to_be_bytes());
        assert!(matches!(handle_query(&pkt), Dns::NotOurs));
    }
}
