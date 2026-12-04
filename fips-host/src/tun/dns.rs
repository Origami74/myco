//! System-wide `.fips` DNS for the apps on the TUN.
//!
//! The platform advertises [`DNS_SENTINEL`] (`fd00::53`) as the TUN's DNS
//! server. It sits inside the routed `fd00::/8` but is never a node's own
//! address, so the OS resolver's queries come out of the TUN rather than being
//! delivered locally. [`handle_query`] takes them off the app→mesh path.
//!
//! Resolution is not done here. `.fips` queries go to the node's own responder
//! ([`crate::names`]), whose answer also teaches the node the peer's key, so
//! the first packet to the name finds a route. The answer is spliced back into
//! a reply packet for the TUN.
//!
//! Because the sentinel is the only resolver the TUN advertises, every name
//! the device looks up arrives here: non-`.fips` queries are relayed to a real
//! resolver ([`Bridge::set_upstream_dns`], or [`Hooks::relay_dns`]).
//! Advertising the real resolvers beside the sentinel does not work: the OS
//! may send a `.fips` query to any server in the list, and a real one denies
//! it authoritatively.
//!
//! [`Hooks::relay_dns`]: super::Hooks::relay_dns

use std::net::{Ipv6Addr, SocketAddr};
use std::time::Duration;

use fips::ipv6tun::tcp_mss::recalculate_l4_checksum;

use super::Bridge;

/// The DNS server the TUN advertises, `fd00::53`. Inside the routed `fd00::/8`
/// prefix, and astronomically unlikely to collide with an npub-derived node
/// address (those fill all 128 bits from a hash). Never the TUN's own
/// address: the kernel would deliver that locally.
pub const DNS_SENTINEL: Ipv6Addr = Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0x53);

const IPV6_HEADER_LEN: usize = 40;
const UDP_HEADER_LEN: usize = 8;
const NEXT_HEADER_UDP: u8 = 17;
const DNS_PORT: u16 = 53;

/// How long to wait for an upstream resolver before giving up on a query. The
/// OS resolver has its own, longer timeout, so a lost query costs a retry
/// rather than a hang.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(4);

/// Take `packet` if it is a UDP DNS query to `[fd00::53]:53`, and answer it
/// later through [`Bridge::push_local`]. True when it was taken: the caller
/// must not send it on, whatever happens to the query.
pub(super) fn handle_query(bridge: &Bridge, packet: &[u8]) -> bool {
    let Some((src_addr, src_port, dns_query)) = parse_query(packet) else {
        return false;
    };
    if is_fips_name(dns_query) {
        forward_to_responder(bridge, src_addr, src_port, dns_query);
    } else {
        forward_upstream(bridge, src_addr, src_port, dns_query);
    }
    true
}

/// Split a TUN packet into `(querier addr, querier port, DNS payload)` if it is
/// a UDP DNS query addressed to `[fd00::53]:53`. `None` for anything else.
fn parse_query(packet: &[u8]) -> Option<([u8; 16], u16, &[u8])> {
    // IPv6 only, single UDP header (no extension headers — mesh DNS has none).
    if packet.len() < IPV6_HEADER_LEN + UDP_HEADER_LEN {
        return None;
    }
    if packet[0] >> 4 != 6 || packet[6] != NEXT_HEADER_UDP {
        return None;
    }
    if packet[24..40] != DNS_SENTINEL.octets() {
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
    let src_addr = packet[8..24].try_into().expect("16 bytes");
    Some((src_addr, src_port, dns_query))
}

/// Send a `.fips` query to the node's own responder and put its answer on the
/// TUN.
///
/// On its own thread: the caller is the TUN read loop, and blocking it would
/// stall every other packet on the device. Mesh DNS volume is low enough that
/// a thread per outstanding query is cheaper than the machinery to avoid one.
///
/// With no responder published (the node is stopped, or its bind failed),
/// nothing is sent and the name does not resolve. That is the honest outcome:
/// answering here would resolve a name the node cannot reach.
fn forward_to_responder(bridge: &Bridge, querier: [u8; 16], src_port: u16, dns_query: &[u8]) {
    let Some(addr) = crate::names::responder() else {
        return;
    };
    let query = dns_query.to_vec();
    let bridge = bridge.clone();
    std::thread::spawn(move || {
        if let Some(reply) = crate::names::ask(addr, &query) {
            bridge.push_local(build_reply(&querier, src_port, &reply));
        }
    });
}

/// Relay a non-`.fips` query and put the reply on the TUN when it comes back:
/// through [`super::Hooks::relay_dns`] when the embedder takes it, else to
/// every upstream resolver at once, first answer wins. On its own thread, for
/// the reason [`forward_to_responder`] gives.
///
/// Asked in turn, one resolver that never answers (a roaming SIM's carrier
/// DNS, unreachable over the Wi-Fi the query leaves by) cost the full timeout
/// before the next was tried, and two of them outlasted the OS resolver.
///
/// The socket is plain: the platform must not route the resolvers into the
/// TUN, so the query leaves by the real network without being protected.
fn forward_upstream(bridge: &Bridge, querier: [u8; 16], src_port: u16, dns_query: &[u8]) {
    let query = dns_query.to_vec();
    let bridge = bridge.clone();
    std::thread::spawn(move || {
        let reply = match bridge.hooks().relay_dns(&query) {
            Some(reply) => reply,
            None => ask_upstream(&bridge.upstream_dns(), &query),
        };
        // Only an answer to this query: same transaction id.
        if let Some(reply) = reply.filter(|r| r.len() >= 2 && r[..2] == query[..2]) {
            bridge.push_local(build_reply(&querier, src_port, &reply));
        }
    });
}

/// Ask every server in `servers` at once; the first reply from one of them.
fn ask_upstream(servers: &[SocketAddr], query: &[u8]) -> Option<Vec<u8>> {
    if servers.is_empty() {
        return None; // nothing to relay to; the querier times out and retries
    }
    let sock = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    let sent: Vec<SocketAddr> = servers
        .iter()
        .filter(|server| sock.send_to(query, server).is_ok())
        .copied()
        .collect();
    if sent.is_empty() {
        return None;
    }
    let deadline = std::time::Instant::now() + UPSTREAM_TIMEOUT;
    let mut buf = [0u8; 1500];
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || sock.set_read_timeout(Some(left)).is_err() {
            return None;
        }
        match sock.recv_from(&mut buf) {
            // Only a reply from a server we asked, with the query's
            // transaction id.
            Ok((n, from))
                if sent.iter().any(|s| s.ip() == from.ip()) && n >= 2 && buf[..2] == query[..2] =>
            {
                return Some(buf[..n].to_vec());
            }
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

/// Walk the QNAME in `dns_query` (wire format, labels after the 12-byte
/// header). Returns the offset just past the terminating zero label, plus
/// whether the name's last label is `fips` (case-insensitive).
fn scan_qname(dns_query: &[u8]) -> Option<(usize, bool)> {
    let mut i = 12; // skip the fixed header
    let mut last: &[u8] = &[];
    loop {
        let len = *dns_query.get(i)? as usize;
        if len == 0 {
            return Some((i + 1, last.eq_ignore_ascii_case(b"fips")));
        }
        // Compression pointers never appear in a question's QNAME.
        if len > 63 {
            return None;
        }
        last = dns_query.get(i + 1..i + 1 + len)?;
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
fn build_reply(orig_src_addr: &[u8; 16], orig_src_port: u16, dns_reply: &[u8]) -> Vec<u8> {
    let udp_len = UDP_HEADER_LEN + dns_reply.len();
    let mut pkt = vec![0u8; IPV6_HEADER_LEN + udp_len];

    // IPv6 header: version 6, the sentinel as source, the querier as destination.
    pkt[0] = 0x60;
    pkt[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes()); // payload length
    pkt[6] = NEXT_HEADER_UDP;
    pkt[7] = 64; // hop limit
    pkt[8..24].copy_from_slice(&DNS_SENTINEL.octets());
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
    use crate::tun::NoHooks;

    const SENTINEL: [u8; 16] = DNS_SENTINEL.octets();
    const NPUB: &str = "npub1mqelkzqp4659fws35h2wvr7z9caka5ml8qddj3ssnwaulwpxdd9sdc3esw";

    /// Build a minimal IPv6/UDP DNS query packet for `qname` to `[dst]:53`.
    pub(crate) fn make_query(qname: &str, dst: [u8; 16]) -> Vec<u8> {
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

    /// A `.fips` query is taken here whatever happens next: never handed to
    /// the mesh, and never answered locally, which would give the caller an
    /// address the node has no key for.
    #[test]
    fn a_fips_query_is_consumed_but_not_answered_locally() {
        let bridge = Bridge::new(NoHooks);
        let pkt = make_query(&format!("{NPUB}.fips"), SENTINEL);
        assert!(
            handle_query(&bridge, &pkt),
            "a .fips query is ours, so it must never reach the mesh"
        );
    }

    /// The responder returns a DNS payload, not a packet: the reply is
    /// addressed back to the querier from the sentinel.
    #[test]
    fn reply_packets_are_addressed_back_to_the_querier() {
        let pkt = make_query(&format!("{NPUB}.fips"), SENTINEL);
        let querier: [u8; 16] = pkt[8..24].try_into().unwrap();
        let reply = build_reply(&querier, 40000, b"\x12\x34payload");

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
        // The sentinel is the TUN's only resolver, so a non-`.fips` name must
        // be relayed rather than answered (or denied) here.
        let bridge = Bridge::new(NoHooks);
        let pkt = make_query("google.com", SENTINEL);
        assert!(handle_query(&bridge, &pkt), "non-.fips must be relayed");
    }

    /// An embedder that takes non-`.fips` DNS (an exit) answers it; only a
    /// reply with the query's id reaches the TUN.
    #[test]
    fn relay_hook_answers_and_mismatched_ids_are_dropped() {
        struct Echo;
        impl crate::tun::Hooks for Echo {
            fn relay_dns(&self, query: &[u8]) -> Option<Option<Vec<u8>>> {
                let mut reply = query.to_vec();
                if query.get(12) == Some(&3) {
                    reply[0] ^= 0xff; // "bad.com": a reply to some other query
                }
                Some(Some(reply))
            }
        }
        let bridge = Bridge::new(Echo);
        assert!(handle_query(&bridge, &make_query("good.com", SENTINEL)));
        let reply = bridge.next_packet(Duration::from_secs(2)).expect("reply");
        assert_eq!(&reply[8..24], &SENTINEL);
        assert_eq!(u16::from_be_bytes([reply[42], reply[43]]), 40000);

        assert!(handle_query(&bridge, &make_query("bad.com", SENTINEL)));
        assert_eq!(bridge.next_packet(Duration::from_millis(300)), None);
    }

    #[test]
    fn ignores_wrong_destination() {
        // Same query but to a non-sentinel address → not ours, forward to mesh.
        let bridge = Bridge::new(NoHooks);
        let other = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9];
        let pkt = make_query(&format!("{NPUB}.fips"), other);
        assert!(!handle_query(&bridge, &pkt));
    }

    #[test]
    fn ignores_non_dns_udp() {
        let bridge = Bridge::new(NoHooks);
        let mut pkt = make_query("whatever.fips", SENTINEL);
        // Change dst port away from 53.
        pkt[42..44].copy_from_slice(&4870u16.to_be_bytes());
        assert!(!handle_query(&bridge, &pkt));
    }
}
