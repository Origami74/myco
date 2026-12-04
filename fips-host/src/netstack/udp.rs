//! UDP on the stack's address: datagrams in and out, no smoltcp.
//!
//! UDP needs no state machine, so this side never touches the TCP driver or
//! its lock: whether the stack stopped is an atomic. A bound port has an
//! inbox; [`Netstack::offer`] drops each
//! datagram for it straight in, and a reader is woken. Sending writes the
//! IPv6 and UDP headers and hands the packet to the stack's egress.
//!
//! A datagram goes out whole in one packet of at most [`IPV6_MIN_MTU`]
//! bytes, or not at all ([`UDP_MAX_PAYLOAD`]). FIPS answers a bigger packet
//! with a Packet Too Big this stack never reads, and a packet FIPS split into
//! fragments on a narrow path arrives as next header 44, which is not taken
//! here: a datagram that needs reassembly is lost.
//!
//! What a peer can do to it: fill one socket's inbox ([`UDP_QUEUE`]
//! datagrams or [`UDP_QUEUE_BYTES`] bytes), after which that socket's next
//! datagrams are dropped (UDP's own contract). Ephemeral ports are picked at
//! random, so the socket to fill has to be found first. A datagram with
//! a bad length or checksum is dropped too.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use super::{Shared, IPV6_MIN_MTU};

/// Datagrams one socket holds before it drops new ones.
pub const UDP_QUEUE: usize = 256;
/// Payload bytes one socket holds before it drops new datagrams.
pub const UDP_QUEUE_BYTES: usize = 256 * 1024;
/// The largest payload [`UdpSocket::send_to`] takes: what fits one
/// [`IPV6_MIN_MTU`] packet after the IPv6 and UDP headers.
pub const UDP_MAX_PAYLOAD: usize = IPV6_MIN_MTU - 40 - 8;
/// IPv6 next-header value for UDP.
const UDP: u8 = 17;
/// The hop limit on what the stack sends.
const HOP_LIMIT: u8 = 64;

/// One bound port's arrivals.
#[derive(Default)]
pub(super) struct Inbox {
    queue: VecDeque<(Vec<u8>, SocketAddrV6)>,
    /// Payload bytes in `queue`.
    bytes: usize,
    waker: Option<Waker>,
}

/// The ports UDP sockets hold, with their inboxes.
#[derive(Default)]
pub(super) struct Ports {
    pub(super) bound: std::collections::HashMap<u16, Arc<Mutex<Inbox>>>,
}

/// `(source, destination port, payload)` of a UDP datagram to `ours`, its
/// length and checksum checked. `None` for anything else.
pub(super) fn parse<'a>(
    packet: &'a [u8],
    ours: &Ipv6Addr,
) -> Option<(SocketAddrV6, u16, &'a [u8])> {
    if packet.len() < 48 || packet[0] >> 4 != 6 || packet[6] != UDP {
        return None;
    }
    if packet[24..40] != ours.octets() {
        return None;
    }
    let payload_len = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let udp = packet.get(40..40 + payload_len)?;
    // A peer chooses every byte here: no index before its length is known.
    if udp.len() < 8 {
        return None;
    }
    let udp_len = u16::from_be_bytes([udp[4], udp[5]]) as usize;
    if udp_len < 8 || udp_len != udp.len() {
        return None;
    }
    let src: [u8; 16] = packet[8..24].try_into().ok()?;
    let src = Ipv6Addr::from(src);
    // IPv6 makes the UDP checksum mandatory: zero is invalid.
    if udp[6..8] == [0, 0] || checksum(&src, ours, udp) != 0 {
        return None;
    }
    let src_port = u16::from_be_bytes([udp[0], udp[1]]);
    let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
    Some((SocketAddrV6::new(src, src_port, 0, 0), dst_port, &udp[8..]))
}

/// The ones' complement sum over the IPv6 pseudo-header and `udp` (header
/// included). Zero for a datagram whose checksum field is right.
fn checksum(src: &Ipv6Addr, dst: &Ipv6Addr, udp: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut add = |bytes: &[u8]| {
        let (pairs, rest) = bytes.as_chunks::<2>();
        for pair in pairs {
            sum += u16::from_be_bytes(*pair) as u32;
        }
        if let [last] = rest {
            sum += (*last as u32) << 8;
        }
    };
    add(&src.octets());
    add(&dst.octets());
    add(&(udp.len() as u32).to_be_bytes());
    add(&[0, 0, 0, UDP]);
    add(udp);
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// One IPv6 packet carrying `payload` from `src` to `dst`.
fn packet(src: SocketAddrV6, dst: SocketAddrV6, payload: &[u8]) -> io::Result<Vec<u8>> {
    let udp_len = 8 + payload.len();
    if udp_len > u16::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "datagram too large",
        ));
    }
    let mut out = Vec::with_capacity(40 + udp_len);
    out.extend_from_slice(&[0x60, 0, 0, 0]);
    out.extend_from_slice(&(udp_len as u16).to_be_bytes());
    out.push(UDP);
    out.push(HOP_LIMIT);
    out.extend_from_slice(&src.ip().octets());
    out.extend_from_slice(&dst.ip().octets());
    out.extend_from_slice(&src.port().to_be_bytes());
    out.extend_from_slice(&dst.port().to_be_bytes());
    out.extend_from_slice(&(udp_len as u16).to_be_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(payload);
    let sum = checksum(src.ip(), dst.ip(), &out[40..]);
    // A computed zero is sent as all ones (RFC 768, RFC 8200 §8.1).
    let sum = if sum == 0 { 0xffff } else { sum };
    out[46..48].copy_from_slice(&sum.to_be_bytes());
    Ok(out)
}

#[cfg(test)]
pub(super) fn tests_packet(src: SocketAddrV6, dst: SocketAddrV6, payload: &[u8]) -> Vec<u8> {
    packet(src, dst, payload).unwrap()
}

/// A number a peer cannot predict: std's per-process random hash keys over
/// the time and a counter. Not cryptographic; enough to scatter port picks.
fn random() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    h.write_u64(nanos);
    h.finish()
}

/// Whether `addr` is on the mesh: FIPS routes `fd00::/8` and nothing else.
pub fn is_mesh(addr: &Ipv6Addr) -> bool {
    addr.octets()[0] == 0xfd
}

impl Shared {
    /// Take a UDP datagram for a bound port. `false` if it is not one.
    pub(super) fn deliver_udp(&self, packet: &[u8]) -> bool {
        let Some((from, port, payload)) = parse(packet, &self.addr) else {
            return false;
        };
        let inbox = self.udp_ports().bound.get(&port).cloned();
        let Some(inbox) = inbox else {
            return false;
        };
        let waker = {
            let mut inbox = inbox.lock().unwrap_or_else(|e| e.into_inner());
            if inbox.queue.len() >= UDP_QUEUE || inbox.bytes + payload.len() > UDP_QUEUE_BYTES {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return true;
            }
            inbox.bytes += payload.len();
            inbox.queue.push_back((payload.to_vec(), from));
            inbox.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        true
    }

    /// Wake every UDP reader: the stack stopped.
    pub(super) fn wake_udp_readers(&self) {
        let inboxes: Vec<_> = self.udp_ports().bound.values().cloned().collect();
        for inbox in inboxes {
            let waker = inbox.lock().unwrap_or_else(|e| e.into_inner()).waker.take();
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub(super) fn udp_ports(&self) -> std::sync::MutexGuard<'_, Ports> {
        self.udp.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `port` has a UDP socket bound.
    pub(super) fn udp_bound(&self, port: u16) -> bool {
        self.udp_ports().bound.contains_key(&port)
    }
}

/// A UDP socket on the stack's mesh address. Reaches mesh addresses only.
/// The port is freed when it is dropped.
///
/// One reader at a time: the inbox keeps a single waker, so of two tasks
/// waiting in [`poll_recv_from`](Self::poll_recv_from) at once only the last
/// to register is woken.
pub struct UdpSocket {
    shared: Arc<Shared>,
    port: u16,
    inbox: Arc<Mutex<Inbox>>,
}

impl std::fmt::Debug for UdpSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UdpSocket")
            .field("local", &self.local_addr())
            .finish_non_exhaustive()
    }
}

impl super::Netstack {
    /// Bind a UDP socket as `local`, which must be the stack's identity
    /// ([`io::ErrorKind::AddrNotAvailable`] if not), on `port`, or for `0` on
    /// a free one picked at random from the ephemeral range, so a peer cannot
    /// guess the next socket's port and fill its inbox before it is used.
    pub fn bind_udp(&self, local: &crate::LocalIdentity, port: u16) -> io::Result<UdpSocket> {
        self.check_local(local)?;
        if self.shared.stopped() {
            return Err(super::stopped());
        }
        let mut ports = self.shared.udp_ports();
        let port = if port == 0 {
            let (start, end) = (*self.shared.ephemeral.start(), *self.shared.ephemeral.end());
            let span = u32::from(end - start) + 1;
            let first = (random() % u64::from(span)) as u32;
            (0..span)
                .map(|i| start + ((first + i) % span) as u16)
                .find(|candidate| !ports.bound.contains_key(candidate))
                .ok_or_else(|| io::Error::new(io::ErrorKind::AddrInUse, "no free UDP port"))?
        } else if ports.bound.contains_key(&port) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("UDP port {port} is bound"),
            ));
        } else {
            port
        };
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        ports.bound.insert(port, inbox.clone());
        Ok(UdpSocket {
            shared: self.shared.clone(),
            port,
            inbox,
        })
    }
}

impl UdpSocket {
    pub fn local_addr(&self) -> SocketAddrV6 {
        SocketAddrV6::new(self.shared.addr, self.port, 0, 0)
    }

    /// Send one datagram. Only mesh addresses (`fd00::/8`) are reachable:
    /// anything else is `NetworkUnreachable`. A payload over
    /// [`UDP_MAX_PAYLOAD`] is `InvalidInput`: the mesh would not carry it.
    pub fn send_to(&self, payload: &[u8], to: SocketAddrV6) -> io::Result<usize> {
        if !is_mesh(to.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::NetworkUnreachable,
                "not a mesh address",
            ));
        }
        if payload.len() > UDP_MAX_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "datagram larger than the mesh carries",
            ));
        }
        if self.shared.stopped() {
            return Err(super::stopped());
        }
        (self.shared.egress)(packet(self.local_addr(), to, payload)?);
        Ok(payload.len())
    }

    /// The next datagram, or `Pending` with `cx` registered to be woken.
    /// An error once the stack has stopped and nothing is left to read.
    pub fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<(Vec<u8>, SocketAddrV6)>> {
        let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
        match inbox.queue.pop_front() {
            Some(datagram) => {
                inbox.bytes -= datagram.0.len();
                Poll::Ready(Ok(datagram))
            }
            None if self.shared.stopped() => Poll::Ready(Err(super::stopped())),
            None => {
                inbox.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    /// The next datagram, or an error once the stack has stopped.
    pub async fn recv_from(&self) -> io::Result<(Vec<u8>, SocketAddrV6)> {
        std::future::poll_fn(|cx| self.poll_recv_from(cx)).await
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        self.shared.udp_ports().bound.remove(&self.port);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_we_build_parses_back() {
        let a: Ipv6Addr = "fd00::a".parse().unwrap();
        let b: Ipv6Addr = "fd00::b".parse().unwrap();
        let p = packet(
            SocketAddrV6::new(a, 4000, 0, 0),
            SocketAddrV6::new(b, 5000, 0, 0),
            b"hello",
        )
        .unwrap();
        let (from, port, payload) = parse(&p, &b).unwrap();
        assert_eq!(from, SocketAddrV6::new(a, 4000, 0, 0));
        assert_eq!(port, 5000);
        assert_eq!(payload, b"hello");
        // Odd length, empty payload.
        let p = packet(
            SocketAddrV6::new(a, 1, 0, 0),
            SocketAddrV6::new(b, 2, 0, 0),
            b"",
        )
        .unwrap();
        assert!(parse(&p, &b).is_some());
    }

    #[test]
    fn a_corrupt_or_misaddressed_datagram_is_not_ours() {
        let a: Ipv6Addr = "fd00::a".parse().unwrap();
        let b: Ipv6Addr = "fd00::b".parse().unwrap();
        let good = packet(
            SocketAddrV6::new(a, 4000, 0, 0),
            SocketAddrV6::new(b, 5000, 0, 0),
            b"hello",
        )
        .unwrap();
        let mut flipped = good.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(parse(&flipped, &b).is_none(), "bad checksum");
        let mut zero = good.clone();
        zero[46] = 0;
        zero[47] = 0;
        assert!(parse(&zero, &b).is_none(), "IPv6 needs a checksum");
        assert!(parse(&good, &a).is_none(), "not to us");
        assert!(parse(&good[..good.len() - 1], &b).is_none(), "truncated");
        // A payload length shorter than a UDP header, with the bytes behind
        // it: refused, not a panic.
        for short in 0..8u16 {
            let mut p = good.clone();
            p[4..6].copy_from_slice(&short.to_be_bytes());
            assert!(parse(&p, &b).is_none(), "payload length {short}");
        }
    }
}
