//! Stateful inbound firewall for the mesh → TUN path.
//!
//! Without it, every mesh node can reach every port any app on the device
//! listens on, as if they shared a LAN: the bridge hands the TUN whatever the
//! netstack does not claim and the kernel delivers it by port. This closes
//! that. Of what arrives for the TUN:
//!
//! - **TCP and UDP** pass when they belong to a flow an app on the device
//!   opened (tracked on the way out, by the full 4-tuple), or when their
//!   destination port is allowlisted. The allowlist is empty by default:
//!   nothing on the device is a mesh server unless the embedder says so.
//! - **ICMPv6** echo requests pass (the kernel answers pings), echo replies
//!   pass for a ping an app sent, and errors (unreachable, packet too big,
//!   time exceeded, parameter problem) pass when they quote a packet of a
//!   tracked flow; path MTU discovery needs those. Other ICMPv6 (neighbour
//!   discovery, MLD) means nothing on a point-to-point tunnel and is dropped.
//! - **Anything else** is dropped: IPv6 extension headers and fragments
//!   included. App traffic on the mesh never carries them, and walking header
//!   chains would give the filter an attack surface of its own.
//!
//! Only the TUN path is filtered. The netstack's own flows never reach it:
//! the bridge offers every packet to the netstack first.
//!
//! The design follows fips2go's `shim/src/filter.rs` (github.com/fr34aky/fips2go):
//! same rules, idle limits and cap. Flows here are keyed by the local address
//! as well as the port, so a device with several mesh addresses (one per app
//! identity, later) keeps their flows apart.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;
const PROTO_ICMPV6: u8 = 58;

const ICMP_ECHO_REQUEST: u8 = 128;
const ICMP_ECHO_REPLY: u8 = 129;

/// How long a TCP flow may sit idle and still admit inbound traffic: long
/// enough for an idle but established connection.
pub const TCP_IDLE: Duration = Duration::from_secs(600);
/// The same for UDP and pings, which are request/response shaped.
pub const UDP_IDLE: Duration = Duration::from_secs(180);
/// Most flows tracked at once. Far above what a phone's apps hold open on the
/// mesh; past it, expired flows are purged, then the stalest is evicted.
pub const MAX_FLOWS: usize = 4096;
/// Most distinct ports a denial is logged for, so a scan cannot flood the log.
const MAX_LOGGED_PORTS: usize = 64;

/// A flow an app opened, from this device's side.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct FlowKey {
    proto: u8,
    local_addr: [u8; 16],
    /// For a ping, its identifier.
    local_port: u16,
    remote_addr: [u8; 16],
    /// 0 for a ping.
    remote_port: u16,
}

impl FlowKey {
    fn idle_limit(&self) -> Duration {
        if self.proto == PROTO_TCP {
            TCP_IDLE
        } else {
            UDP_IDLE
        }
    }
}

/// What a packet is, as far as the firewall cares. Addresses as on the wire.
enum Parsed {
    /// TCP or UDP right after the fixed header.
    Ports {
        proto: u8,
        src: [u8; 16],
        sport: u16,
        dst: [u8; 16],
        dport: u16,
    },
    Icmp {
        src: [u8; 16],
        dst: [u8; 16],
        kind: u8,
    },
    /// Not IPv6, truncated, extension headers, or another protocol.
    Other,
}

fn addr(packet: &[u8], at: usize) -> [u8; 16] {
    packet[at..at + 16].try_into().expect("16 bytes")
}

fn port(packet: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([packet[at], packet[at + 1]])
}

fn parse(packet: &[u8]) -> Parsed {
    if packet.len() < 40 || packet[0] >> 4 != 6 {
        return Parsed::Other;
    }
    let (src, dst) = (addr(packet, 8), addr(packet, 24));
    match packet[6] {
        PROTO_TCP | PROTO_UDP if packet.len() >= 44 => Parsed::Ports {
            proto: packet[6],
            src,
            sport: port(packet, 40),
            dst,
            dport: port(packet, 42),
        },
        PROTO_ICMPV6 if packet.len() >= 48 => Parsed::Icmp {
            src,
            dst,
            kind: packet[40],
        },
        _ => Parsed::Other,
    }
}

/// The flow a ping belongs to: echo request or reply with its identifier.
fn echo_key(local: [u8; 16], remote: [u8; 16], packet: &[u8], at: usize) -> FlowKey {
    FlowKey {
        proto: PROTO_ICMPV6,
        local_addr: local,
        local_port: port(packet, at + 4),
        remote_addr: remote,
        remote_port: 0,
    }
}

/// The flow an ICMPv6 error is about: the packet it quotes, which this device
/// sent, so its source is the local end. `None` when the quote is too short to
/// tell, or is not addressed from where the error is addressed to.
fn quoted_flow(packet: &[u8], error_dst: [u8; 16]) -> Option<FlowKey> {
    // ICMPv6 header (8 bytes), then the invoking packet.
    const Q: usize = 48;
    let quoted = packet.get(Q..)?;
    if quoted.len() < 44 || quoted[0] >> 4 != 6 {
        return None;
    }
    let (local, remote) = (addr(quoted, 8), addr(quoted, 24));
    if local != error_dst {
        return None;
    }
    match quoted[6] {
        PROTO_TCP | PROTO_UDP => Some(FlowKey {
            proto: quoted[6],
            local_addr: local,
            local_port: port(quoted, 40),
            remote_addr: remote,
            remote_port: port(quoted, 42),
        }),
        PROTO_ICMPV6 if quoted.len() >= 48 && quoted[40] == ICMP_ECHO_REQUEST => {
            Some(echo_key(local, remote, quoted, 40))
        }
        _ => None,
    }
}

/// See the [module docs](self). One per [`super::Bridge`]; it outlives a
/// swap of the TUN fd, so apps' flows survive one.
pub struct Firewall {
    allowed: RwLock<Vec<u16>>,
    flows: Mutex<HashMap<FlowKey, Instant>>,
    logged: Mutex<HashSet<u16>>,
}

impl Default for Firewall {
    fn default() -> Self {
        Self::new()
    }
}

impl Firewall {
    /// Default-deny, nothing allowlisted.
    pub fn new() -> Self {
        Self {
            allowed: RwLock::new(Vec::new()),
            flows: Mutex::new(HashMap::new()),
            logged: Mutex::new(HashSet::new()),
        }
    }

    /// The destination ports new inbound TCP and UDP flows may open, for apps
    /// on the device that serve the mesh. Replaces the earlier list.
    pub fn set_allowed_ports(&self, ports: &[u16]) {
        let mut ports = ports.to_vec();
        ports.sort_unstable();
        ports.dedup();
        *self.allowed.write().unwrap_or_else(|e| e.into_inner()) = ports;
    }

    /// The ports [`set_allowed_ports`](Self::set_allowed_ports) last set.
    pub fn allowed_ports(&self) -> Vec<u16> {
        self.allowed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Track the flow of a packet an app sends into the mesh.
    pub(crate) fn note_outbound(&self, packet: &[u8]) {
        self.note_outbound_at(packet, Instant::now());
    }

    /// Whether a packet from the mesh may be written to the TUN. Logs the
    /// first denial per port.
    pub(crate) fn allow_inbound(&self, packet: &[u8]) -> bool {
        if self.allow_inbound_at(packet, Instant::now()) {
            return true;
        }
        if let Parsed::Ports {
            proto, src, dport, ..
        } = parse(packet)
        {
            let mut logged = self.logged.lock().unwrap_or_else(|e| e.into_inner());
            if logged.len() < MAX_LOGGED_PORTS && logged.insert(dport) {
                tracing::info!(
                    proto,
                    port = dport,
                    src = %std::net::Ipv6Addr::from(src),
                    "TUN firewall: denied a new inbound flow (allowlist the port if an app serves it)"
                );
            }
        }
        false
    }

    fn note_outbound_at(&self, packet: &[u8], now: Instant) {
        let key = match parse(packet) {
            Parsed::Ports {
                proto,
                src,
                sport,
                dst,
                dport,
            } => FlowKey {
                proto,
                local_addr: src,
                local_port: sport,
                remote_addr: dst,
                remote_port: dport,
            },
            Parsed::Icmp {
                src,
                dst,
                kind: ICMP_ECHO_REQUEST,
            } => echo_key(src, dst, packet, 40),
            _ => return,
        };
        let mut flows = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        if flows.len() >= MAX_FLOWS && !flows.contains_key(&key) {
            flows.retain(|k, seen| now.saturating_duration_since(*seen) < k.idle_limit());
            if flows.len() >= MAX_FLOWS {
                // Still full of live flows: the stalest goes.
                if let Some(oldest) = flows.iter().min_by_key(|(_, t)| **t).map(|(k, _)| *k) {
                    flows.remove(&oldest);
                }
            }
        }
        flows.insert(key, now);
    }

    fn allow_inbound_at(&self, packet: &[u8], now: Instant) -> bool {
        match parse(packet) {
            Parsed::Ports {
                proto,
                src,
                sport,
                dst,
                dport,
            } => {
                let allowed = self.allowed.read().unwrap_or_else(|e| e.into_inner());
                if allowed.binary_search(&dport).is_ok() {
                    return true;
                }
                drop(allowed);
                // Inbound traffic keeps an established flow alive.
                self.live(
                    &FlowKey {
                        proto,
                        local_addr: dst,
                        local_port: dport,
                        remote_addr: src,
                        remote_port: sport,
                    },
                    now,
                    true,
                )
            }
            Parsed::Icmp { src, dst, kind } => match kind {
                ICMP_ECHO_REQUEST => true,
                // A reply or an error says nothing about whether the flow is
                // still wanted: it does not refresh it.
                ICMP_ECHO_REPLY => self.live(&echo_key(dst, src, packet, 40), now, false),
                1..=4 => quoted_flow(packet, dst).is_some_and(|key| self.live(&key, now, false)),
                _ => false,
            },
            Parsed::Other => false,
        }
    }

    /// Whether `key` is a flow that has not idled out; drops it if it has.
    fn live(&self, key: &FlowKey, now: Instant, refresh: bool) -> bool {
        let mut flows = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        match flows.get_mut(key) {
            Some(seen) if now.saturating_duration_since(*seen) < key.idle_limit() => {
                if refresh {
                    *seen = now;
                }
                true
            }
            Some(_) => {
                flows.remove(key);
                false
            }
            None => false,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.flows.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(last: u8) -> [u8; 16] {
        let mut a = [0u8; 16];
        a[0] = 0xfd;
        a[15] = last;
        a
    }

    const ME: u8 = 1;
    const ME2: u8 = 11;
    const PEER: u8 = 2;
    const OTHER: u8 = 3;

    /// IPv6 fixed header + 4 bytes of ports (or ICMPv6 type/code/checksum),
    /// padded to 48 bytes.
    fn pkt(proto: u8, src: [u8; 16], sport: u16, dst: [u8; 16], dport: u16) -> Vec<u8> {
        let mut p = vec![0u8; 48];
        p[0] = 6 << 4;
        p[6] = proto;
        p[8..24].copy_from_slice(&src);
        p[24..40].copy_from_slice(&dst);
        p[40..42].copy_from_slice(&sport.to_be_bytes());
        p[42..44].copy_from_slice(&dport.to_be_bytes());
        p
    }

    fn tcp(src: [u8; 16], sport: u16, dst: [u8; 16], dport: u16) -> Vec<u8> {
        pkt(PROTO_TCP, src, sport, dst, dport)
    }

    fn udp(src: [u8; 16], sport: u16, dst: [u8; 16], dport: u16) -> Vec<u8> {
        pkt(PROTO_UDP, src, sport, dst, dport)
    }

    fn icmp(src: [u8; 16], dst: [u8; 16], kind: u8, ident: u16) -> Vec<u8> {
        let mut p = pkt(PROTO_ICMPV6, src, 0, dst, 0);
        p[40] = kind;
        p[44..46].copy_from_slice(&ident.to_be_bytes());
        p
    }

    /// An ICMPv6 error of `kind` from `from` to `to`, quoting `invoking`.
    fn icmp_error(from: [u8; 16], to: [u8; 16], kind: u8, invoking: &[u8]) -> Vec<u8> {
        let mut p = icmp(from, to, kind, 0);
        p.extend_from_slice(invoking);
        p
    }

    #[test]
    fn new_inbound_flows_are_denied_by_default() {
        let f = Firewall::new();
        assert!(!f.allow_inbound(&tcp(a(PEER), 40000, a(ME), 8080)));
        assert!(!f.allow_inbound(&udp(a(PEER), 40000, a(ME), 5000)));
    }

    #[test]
    fn an_allowlisted_port_admits_both_protocols_and_only_that_port() {
        let f = Firewall::new();
        f.set_allowed_ports(&[8080, 22, 8080]);
        assert_eq!(f.allowed_ports(), vec![22, 8080]);
        assert!(f.allow_inbound(&tcp(a(PEER), 40000, a(ME), 8080)));
        assert!(f.allow_inbound(&udp(a(PEER), 40000, a(ME), 8080)));
        assert!(!f.allow_inbound(&tcp(a(PEER), 40000, a(ME), 8081)));
        f.set_allowed_ports(&[]);
        assert!(!f.allow_inbound(&tcp(a(PEER), 40000, a(ME), 8080)));
    }

    #[test]
    fn replies_to_a_flow_the_device_opened_pass_on_the_exact_tuple_only() {
        let f = Firewall::new();
        f.note_outbound(&tcp(a(ME), 40000, a(PEER), 80));
        assert!(f.allow_inbound(&tcp(a(PEER), 80, a(ME), 40000)));
        // Same ports from another peer.
        assert!(!f.allow_inbound(&tcp(a(OTHER), 80, a(ME), 40000)));
        // Another source port at the right peer.
        assert!(!f.allow_inbound(&tcp(a(PEER), 81, a(ME), 40000)));
        // Another local port.
        assert!(!f.allow_inbound(&tcp(a(PEER), 80, a(ME), 40001)));
        // Another protocol.
        assert!(!f.allow_inbound(&udp(a(PEER), 80, a(ME), 40000)));
    }

    /// One local address's flow admits nothing to another, even on the same
    /// port: per-app identities will give a device several.
    #[test]
    fn flows_are_kept_apart_by_local_address() {
        let f = Firewall::new();
        f.note_outbound(&udp(a(ME), 40000, a(PEER), 53));
        assert!(f.allow_inbound(&udp(a(PEER), 53, a(ME), 40000)));
        assert!(!f.allow_inbound(&udp(a(PEER), 53, a(ME2), 40000)));
    }

    #[test]
    fn flows_idle_out_tcp_after_600s_and_udp_after_180s() {
        let f = Firewall::new();
        let t0 = Instant::now();
        f.note_outbound_at(&tcp(a(ME), 40000, a(PEER), 80), t0);
        f.note_outbound_at(&udp(a(ME), 40001, a(PEER), 53), t0);
        let tcp_in = tcp(a(PEER), 80, a(ME), 40000);
        let udp_in = udp(a(PEER), 53, a(ME), 40001);

        let just_before_udp = t0 + UDP_IDLE - Duration::from_secs(1);
        assert!(f.allow_inbound_at(&udp_in, just_before_udp));
        // Refreshed by that reply: still live a full idle period later.
        assert!(f.allow_inbound_at(&udp_in, just_before_udp + UDP_IDLE - Duration::from_secs(1)));
        assert!(!f.allow_inbound_at(&udp_in, just_before_udp + 2 * UDP_IDLE));

        assert!(f.allow_inbound_at(&tcp_in, t0 + TCP_IDLE - Duration::from_secs(1)));
        assert!(!f.allow_inbound_at(&tcp_in, t0 + 3 * TCP_IDLE));
        // An expired flow is gone, not just ignored.
        assert_eq!(f.len(), 0);
    }

    #[test]
    fn outbound_traffic_keeps_a_flow_alive() {
        let f = Firewall::new();
        let t0 = Instant::now();
        let out = udp(a(ME), 40000, a(PEER), 53);
        f.note_outbound_at(&out, t0);
        f.note_outbound_at(&out, t0 + UDP_IDLE - Duration::from_secs(1));
        assert!(f.allow_inbound_at(
            &udp(a(PEER), 53, a(ME), 40000),
            t0 + UDP_IDLE + Duration::from_secs(10)
        ));
    }

    #[test]
    fn the_table_is_capped_and_evicts_the_stalest_live_flow() {
        let f = Firewall::new();
        let t0 = Instant::now();
        for i in 0..MAX_FLOWS {
            let at = t0 + Duration::from_millis(i as u64);
            f.note_outbound_at(&tcp(a(ME), 1024 + i as u16, a(PEER), 443), at);
        }
        assert_eq!(f.len(), MAX_FLOWS);
        let later = t0 + Duration::from_secs(10);
        f.note_outbound_at(&tcp(a(ME), 9, a(PEER), 443), later);
        assert_eq!(f.len(), MAX_FLOWS);
        // The first (stalest) flow went; the second and the new one stay.
        assert!(!f.allow_inbound_at(&tcp(a(PEER), 443, a(ME), 1024), later));
        assert!(f.allow_inbound_at(&tcp(a(PEER), 443, a(ME), 1025), later));
        assert!(f.allow_inbound_at(&tcp(a(PEER), 443, a(ME), 9), later));
    }

    #[test]
    fn a_full_table_purges_expired_flows_before_evicting_live_ones() {
        let f = Firewall::new();
        let t0 = Instant::now();
        // Half UDP, which idles out first; half TCP, still live later.
        for i in 0..MAX_FLOWS {
            let p = if i % 2 == 0 { PROTO_UDP } else { PROTO_TCP };
            f.note_outbound_at(&pkt(p, a(ME), 1024 + i as u16, a(PEER), 443), t0);
        }
        let later = t0 + UDP_IDLE + Duration::from_secs(1);
        f.note_outbound_at(&udp(a(ME), 9, a(PEER), 53), later);
        assert_eq!(f.len(), MAX_FLOWS / 2 + 1);
        // Every TCP flow survived.
        assert!(f.allow_inbound_at(&tcp(a(PEER), 443, a(ME), 1025), later));
        assert!(f.allow_inbound_at(
            &tcp(a(PEER), 443, a(ME), 1024 + MAX_FLOWS as u16 - 1),
            later
        ));
    }

    #[test]
    fn echo_requests_pass_and_echo_replies_only_answer_our_pings() {
        let f = Firewall::new();
        assert!(f.allow_inbound(&icmp(a(PEER), a(ME), ICMP_ECHO_REQUEST, 7)));
        assert!(!f.allow_inbound(&icmp(a(PEER), a(ME), ICMP_ECHO_REPLY, 7)));
        f.note_outbound(&icmp(a(ME), a(PEER), ICMP_ECHO_REQUEST, 7));
        assert!(f.allow_inbound(&icmp(a(PEER), a(ME), ICMP_ECHO_REPLY, 7)));
        // Another identifier, or another peer.
        assert!(!f.allow_inbound(&icmp(a(PEER), a(ME), ICMP_ECHO_REPLY, 8)));
        assert!(!f.allow_inbound(&icmp(a(OTHER), a(ME), ICMP_ECHO_REPLY, 7)));
    }

    #[test]
    fn errors_pass_only_about_a_tracked_flow() {
        let f = Firewall::new();
        let sent = tcp(a(ME), 40000, a(PEER), 80);
        // Packet too big (2) from a router on the path, unreachable (1) from the peer.
        let too_big = icmp_error(a(OTHER), a(ME), 2, &sent);
        let unreachable = icmp_error(a(PEER), a(ME), 1, &sent);
        assert!(!f.allow_inbound(&too_big), "no such flow yet");
        f.note_outbound(&sent);
        assert!(f.allow_inbound(&too_big));
        assert!(f.allow_inbound(&unreachable));
        // Quoting a flow the device never opened.
        let forged = icmp_error(a(PEER), a(ME), 1, &tcp(a(ME), 40001, a(PEER), 80));
        assert!(!f.allow_inbound(&forged));
        // Quoting a tracked flow, but sent to another local address.
        let misdirected = icmp_error(a(PEER), a(ME2), 1, &sent);
        assert!(!f.allow_inbound(&misdirected));
        // Too short to carry a quote at all.
        assert!(!f.allow_inbound(&icmp(a(PEER), a(ME), 1, 0)));
        // About a ping the device sent.
        let ping = icmp(a(ME), a(PEER), ICMP_ECHO_REQUEST, 9);
        f.note_outbound(&ping);
        assert!(f.allow_inbound(&icmp_error(a(OTHER), a(ME), 3, &ping)));
    }

    #[test]
    fn errors_do_not_keep_a_flow_alive() {
        let f = Firewall::new();
        let t0 = Instant::now();
        let sent = udp(a(ME), 40000, a(PEER), 53);
        f.note_outbound_at(&sent, t0);
        let error = icmp_error(a(PEER), a(ME), 1, &sent);
        assert!(f.allow_inbound_at(&error, t0 + UDP_IDLE - Duration::from_secs(1)));
        assert!(!f.allow_inbound_at(
            &udp(a(PEER), 53, a(ME), 40000),
            t0 + UDP_IDLE + Duration::from_secs(1)
        ));
    }

    #[test]
    fn neighbour_discovery_and_other_icmpv6_are_dropped() {
        let f = Firewall::new();
        for kind in [130, 133, 134, 135, 136, 137, 143, 200] {
            assert!(
                !f.allow_inbound(&icmp(a(PEER), a(ME), kind, 0)),
                "type {kind}"
            );
        }
    }

    #[test]
    fn extension_headers_fragments_and_non_ipv6_are_dropped() {
        let f = Firewall::new();
        f.set_allowed_ports(&[0, 8080]);
        // Hop-by-hop (0), routing (43), fragment (44), destination options (60),
        // even with an allowlisted port where TCP's would be.
        for next in [0u8, 43, 44, 60] {
            assert!(
                !f.allow_inbound(&pkt(next, a(PEER), 40000, a(ME), 8080)),
                "next {next}"
            );
        }
        assert!(!f.allow_inbound(&[0x45u8; 48]));
        assert!(!f.allow_inbound(&[0x60u8; 20]));
        // TCP truncated before its ports.
        assert!(!f.allow_inbound(&tcp(a(PEER), 1, a(ME), 8080)[..42]));
    }

    /// Outbound, a packet the firewall cannot read is not tracked, so its
    /// replies are not admitted either.
    #[test]
    fn outbound_extension_headers_open_no_flow() {
        let f = Firewall::new();
        f.note_outbound(&pkt(44, a(ME), 40000, a(PEER), 80));
        assert_eq!(f.len(), 0);
    }
}
