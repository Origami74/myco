//! **The system TUN**: other apps on the device on the mesh.
//!
//! The node runs with an app-owned TUN: two packet channels, no system
//! device. The app's own sockets end those packets in process, on
//! [`crate::netstack`]. Everything else the node delivers is for other apps,
//! and reaches them only through a TUN the platform opens (Android's
//! `VpnService`), when the user lets them on the mesh. The node never needs
//! that TUN; it only exposes the mesh to other apps.
//!
//! - [`Bridge`] — sits between the node's channels, the netstack and the TUN.
//!   Inbound, the netstack takes what it [claims](Netstack::claims), then
//!   the apps sharing the node ([`set_share`](Bridge::set_share)) take their
//!   own, and the TUN gets the rest, or nothing gets it when no TUN is attached. Outbound,
//!   it takes what an app sends into the TUN: DNS to [`DNS_SENTINEL`] is
//!   answered here, mesh packets go to the node, anything else to
//!   [`Hooks::off_mesh`].
//! - [`Firewall`] — what the bridge lets through to the TUN: replies to flows
//!   the device's apps opened, and new flows only to allowlisted ports.
//! - [`Pump`] — two native threads that read and write the TUN's fd, so no
//!   packet crosses into the platform's runtime.
//!
//! The embedder supplies the platform and its policy: the fd, and [`Hooks`].

use std::net::{Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::mpsc::Sender as MeshSender;

use crate::netstack::Netstack;

mod dns;
mod firewall;
mod pump;

pub use dns::DNS_SENTINEL;
pub use firewall::{Firewall, MAX_FLOWS, TCP_IDLE, UDP_IDLE};
pub use pump::{Pump, SwapError};

/// What the embedder decides about packets the bridge does not handle itself.
pub trait Hooks: Send + Sync + 'static {
    /// A packet read from the TUN that is not for the mesh (`fd00::/8`): IPv4,
    /// or public IPv6 a wider route drew in. Dropped by default.
    fn off_mesh(&self, packet: Vec<u8>) {
        drop(packet);
    }

    /// Answer a non-`.fips` DNS query some other way than the upstream
    /// resolvers ([`Bridge::set_upstream_dns`]), such as through an exit.
    /// Called on the query's own thread, so it may block. `None` asks the
    /// upstream resolvers; `Some(None)` drops the query.
    fn relay_dns(&self, query: &[u8]) -> Option<Option<Vec<u8>>> {
        let _ = query;
        None
    }
}

/// [`Hooks`] that keep every default.
pub struct NoHooks;

impl Hooks for NoHooks {}

/// See the [module docs](self). Cheap to clone; clones share one bridge.
#[derive(Clone)]
pub struct Bridge {
    inner: Arc<Inner>,
}

struct Inner {
    hooks: Box<dyn Hooks>,
    /// The installed node's outbound channel.
    outbound: Mutex<Option<MeshSender<Vec<u8>>>>,
    /// Everything bound for the TUN fd, in one queue: the node's inbound
    /// packets and locally made ones ([`Bridge::push_local`]). One queue, so
    /// [`Bridge::next_packet`] wakes for either at once.
    to_tun_tx: std::sync::mpsc::Sender<Vec<u8>>,
    to_tun_rx: Mutex<std::sync::mpsc::Receiver<Vec<u8>>>,
    /// Whether a TUN fd is being pumped. Without one, inbound packets the
    /// netstack does not claim have nowhere to go and are dropped, rather
    /// than queued for a reader that is not coming.
    attached: AtomicBool,
    /// See [`Bridge::mss_ceiling`].
    max_mss: AtomicU16,
    netstack: OnceLock<Netstack>,
    /// Other apps sharing the node: offered what the netstack does not claim.
    share: OnceLock<crate::share::Hub>,
    /// Filters what reaches the TUN; outlives the fd.
    firewall: Firewall,
    /// A packet a retired writer took off the queue, for the next to write.
    held: Mutex<Option<Vec<u8>>>,
    /// Real resolvers for non-`.fips` queries.
    upstream: Mutex<Vec<SocketAddr>>,
}

impl Bridge {
    pub fn new(hooks: impl Hooks) -> Self {
        let (to_tun_tx, to_tun_rx) = std::sync::mpsc::channel();
        Self {
            inner: Arc::new(Inner {
                hooks: Box::new(hooks),
                outbound: Mutex::new(None),
                to_tun_tx,
                to_tun_rx: Mutex::new(to_tun_rx),
                attached: AtomicBool::new(false),
                // FIPS's effective MTU on its default transports, the IPv6
                // minimum, less the IPv6 and TCP headers.
                max_mss: AtomicU16::new(1220),
                netstack: OnceLock::new(),
                share: OnceLock::new(),
                firewall: Firewall::new(),
                held: Mutex::new(None),
                upstream: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Hand inbound packets to `stack` first, for whatever it
    /// [claims](Netstack::claims). Once per bridge; false if one is set.
    pub fn set_netstack(&self, stack: Netstack) -> bool {
        self.inner.netstack.set(stack).is_ok()
    }

    /// Hand inbound packets the netstack does not claim to `hub` next, for
    /// the apps sharing the node ([`crate::share`]); the TUN gets what it
    /// hands back. Once per bridge; false if one is set.
    pub fn set_share(&self, hub: crate::share::Hub) -> bool {
        self.inner.share.set(hub).is_ok()
    }

    /// Install a node's app-owned-TUN channel ends (from
    /// `fips::Node::enable_app_owned_tun`) and its MSS ceiling
    /// (`effective_ipv6_mtu - 60`). Replaces any earlier node's.
    pub fn install(
        &self,
        outbound_tx: MeshSender<Vec<u8>>,
        inbound_rx: std::sync::mpsc::Receiver<Vec<u8>>,
        max_mss: u16,
    ) {
        *self.inner.outbound.lock().unwrap() = Some(outbound_tx);
        let bridge = self.clone();
        // Ends by itself when the node it belongs to is dropped.
        std::thread::spawn(move || {
            for packet in inbound_rx {
                bridge.inbound(packet);
            }
        });
        self.inner.max_mss.store(max_mss, Ordering::Relaxed);
    }

    /// One packet from the node: the netstack's, a sharing app's, the TUN's
    /// if the firewall lets it through, or nobody's.
    fn inbound(&self, mut packet: Vec<u8>) {
        // Whichever end terminates the flow, so a peer that does not clamp
        // its own SYN is still sent segments that fit.
        self.clamp_mss(&mut packet, Direction::Inbound);
        let packet = match self.inner.netstack.get() {
            Some(stack) => match stack.offer(packet) {
                Ok(()) => return,
                Err(packet) => packet,
            },
            None => packet,
        };
        let packet = match self.inner.share.get() {
            Some(hub) => match hub.offer(packet) {
                Ok(()) => return,
                Err(packet) => packet,
            },
            None => packet,
        };
        if !self.inner.attached.load(Ordering::Relaxed) {
            return;
        }
        if !self.inner.firewall.allow_inbound(&packet) {
            return;
        }
        let _ = self.inner.to_tun_tx.send(packet);
    }

    /// Send a packet to the node. Dropped when no node is installed or its
    /// queue is full; TCP sends it again. The netstack's way out.
    pub fn to_mesh(&self, packet: Vec<u8>) -> bool {
        match self.inner.outbound.lock().unwrap().as_ref() {
            Some(tx) => tx.try_send(packet).is_ok(),
            None => false,
        }
    }

    /// Queue a locally made packet for the TUN fd: a DNS reply, or an
    /// embedder's own (an exit's stack).
    pub fn push_local(&self, packet: Vec<u8>) {
        let _ = self.inner.to_tun_tx.send(packet);
    }

    /// app → mesh: a packet read from the TUN fd. DNS to the sentinel is
    /// answered here; a mesh packet opens or refreshes its flow in the
    /// [`Firewall`], is clamped and sent to the node; anything
    /// else goes to [`Hooks::off_mesh`]. False only when a mesh packet found
    /// no node or a full queue.
    pub fn send_packet(&self, mut packet: Vec<u8>) -> bool {
        // A query to the sentinel is ours, answered later through
        // `push_local`, and must not reach the mesh either way.
        if dns::handle_query(self, &packet) {
            return true;
        }
        if !is_mesh_bound(&packet) {
            self.inner.hooks.off_mesh(packet);
            return true; // consumed = carried or dropped
        }
        self.inner.firewall.note_outbound(&packet);
        self.clamp_mss(&mut packet, Direction::Outbound);
        self.to_mesh(packet)
    }

    /// mesh → app: the next packet for the TUN fd, waiting up to `timeout`.
    pub fn next_packet(&self, timeout: Duration) -> Option<Vec<u8>> {
        self.inner.to_tun_rx.lock().ok()?.recv_timeout(timeout).ok()
    }

    /// The real resolvers non-`.fips` queries are relayed to, replacing any
    /// earlier set. The platform supplies them from the network underneath.
    pub fn set_upstream_dns(&self, servers: Vec<SocketAddr>) {
        *self.inner.upstream.lock().unwrap() = servers;
    }

    /// The firewall in front of the TUN, to allowlist ports on.
    pub fn firewall(&self) -> &Firewall {
        &self.inner.firewall
    }

    pub(crate) fn hold(&self, packet: Vec<u8>) {
        *self.inner.held.lock().unwrap_or_else(|e| e.into_inner()) = Some(packet);
    }

    pub(crate) fn take_held(&self) -> Option<Vec<u8>> {
        self.inner
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub(crate) fn set_attached(&self, attached: bool) {
        self.inner.attached.store(attached, Ordering::Relaxed);
    }

    fn hooks(&self) -> &dyn Hooks {
        &*self.inner.hooks
    }

    fn upstream_dns(&self) -> Vec<SocketAddr> {
        self.inner.upstream.lock().unwrap().clone()
    }

    /// The largest TCP MSS for segments to and from `peer`.
    ///
    /// One value for every peer today: the node's `effective_ipv6_mtu - 60`,
    /// given at [`install`](Self::install). The path to one peer can be
    /// narrower (a BLE link under 1357 bytes); a per-destination clamp
    /// replaces this body once fips exposes the path MTU it learns.
    pub fn mss_ceiling(&self, peer: Ipv6Addr) -> u16 {
        let _ = peer;
        self.inner.max_mss.load(Ordering::Relaxed)
    }

    /// Clamp a TCP SYN's MSS to [`mss_ceiling`](Self::mss_ceiling) for the
    /// packet's remote end. Leaves anything else alone.
    fn clamp_mss(&self, packet: &mut [u8], direction: Direction) {
        let peer = match (packet.get(8..24), packet.get(24..40)) {
            (Some(src), Some(dst)) => {
                let side = match direction {
                    Direction::Inbound => src,
                    Direction::Outbound => dst,
                };
                Ipv6Addr::from(<[u8; 16]>::try_from(side).expect("16 bytes"))
            }
            _ => return,
        };
        fips::ipv6tun::tcp_mss::clamp_tcp_mss(packet, self.mss_ceiling(peer));
    }
}

/// Which way a packet travels, relative to this device.
#[derive(Clone, Copy)]
enum Direction {
    /// From the mesh.
    Inbound,
    /// To the mesh.
    Outbound,
}

/// True if `packet` is an IPv6 packet for the mesh ULA (`fd00::/8`).
fn is_mesh_bound(packet: &[u8]) -> bool {
    packet.len() >= 40 && packet[0] >> 4 == 6 && packet[24] == 0xfd
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal 40-byte IPv6 header with an `fd00::/8` destination. `tag`
    /// is the low byte of the destination, to tell packets apart.
    pub(crate) fn mesh_packet(tag: u8) -> Vec<u8> {
        let mut p = vec![0u8; 40];
        p[0] = 0x60; // version 6
        p[24] = 0xfd; // dst in fd00::/8
        p[39] = tag;
        p
    }

    const APP: [u8; 16] = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    const PEER: [u8; 16] = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];

    /// A UDP packet with an 8-byte header and no payload.
    fn udp(src: [u8; 16], sport: u16, dst: [u8; 16], dport: u16) -> Vec<u8> {
        let mut p = vec![0u8; 48];
        p[0] = 0x60;
        p[5] = 8; // payload length
        p[6] = 17;
        p[8..24].copy_from_slice(&src);
        p[24..40].copy_from_slice(&dst);
        p[40..42].copy_from_slice(&sport.to_be_bytes());
        p[42..44].copy_from_slice(&dport.to_be_bytes());
        p[45] = 8;
        p
    }

    struct Collect(std::sync::mpsc::Sender<Vec<u8>>);
    impl Hooks for Collect {
        fn off_mesh(&self, packet: Vec<u8>) {
            let _ = self.0.send(packet);
        }
    }

    #[tokio::test]
    async fn install_send_next_roundtrip() {
        let (off_tx, off_rx) = std::sync::mpsc::channel();
        let bridge = Bridge::new(Collect(off_tx));
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        bridge.install(out_tx, in_rx, 1143);
        bridge.set_attached(true);

        // app → mesh: a mesh-bound packet reaches the node outbound channel.
        let pkt = mesh_packet(1);
        assert!(bridge.send_packet(pkt.clone()));
        assert_eq!(out_rx.recv().await.unwrap(), pkt);

        // A non-mesh packet goes to the hook, not into the mesh.
        let mut public = mesh_packet(2);
        public[24] = 0x20; // 2000::/3 — public IPv6
        assert!(bridge.send_packet(public.clone())); // consumed…
        assert!(out_rx.try_recv().is_err()); // …but nothing reached the mesh
        assert_eq!(off_rx.try_recv().unwrap(), public);

        // mesh → app: an answer to a flow an app opened is pulled by
        // next_packet; a packet opening a new flow is not.
        let request = udp(APP, 40000, PEER, 7000);
        assert!(bridge.send_packet(request.clone()));
        assert_eq!(out_rx.recv().await.unwrap(), request);
        in_tx.send(udp(PEER, 7001, APP, 40000)).unwrap();
        let reply = udp(PEER, 7000, APP, 40000);
        in_tx.send(reply.clone()).unwrap();
        assert_eq!(bridge.next_packet(Duration::from_millis(200)), Some(reply));

        // A local packet wakes a waiting reader at once rather than after the
        // node channel's timeout — an exit's TCP depends on it.
        let waiter = {
            let bridge = bridge.clone();
            std::thread::spawn(move || {
                let start = std::time::Instant::now();
                (bridge.next_packet(Duration::from_secs(5)), start.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        bridge.push_local(vec![0x60, 9]);
        let (got, waited) = waiter.join().unwrap();
        assert_eq!(got, Some(vec![0x60, 9]));
        assert!(waited < Duration::from_secs(1), "waited {waited:?}");

        // Nothing pending → timeout.
        assert_eq!(bridge.next_packet(Duration::from_millis(20)), None);

        // An allowlisted port takes new flows.
        bridge.firewall().set_allowed_ports(&[8080]);
        let new_flow = udp(PEER, 7000, APP, 8080);
        in_tx.send(new_flow.clone()).unwrap();
        assert_eq!(
            bridge.next_packet(Duration::from_millis(200)),
            Some(new_flow)
        );

        // With no TUN attached, an inbound packet the netstack does not claim
        // is dropped, not queued.
        bridge.set_attached(false);
        in_tx.send(udp(PEER, 7000, APP, 40000)).unwrap();
        assert_eq!(bridge.next_packet(Duration::from_millis(200)), None);
    }

    #[test]
    fn one_ceiling_for_every_peer_until_fips_exposes_path_mtu() {
        let bridge = Bridge::new(NoHooks);
        assert_eq!(bridge.mss_ceiling("fd00::1".parse().unwrap()), 1220);
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(1);
        let (_in_tx, in_rx) = std::sync::mpsc::channel();
        bridge.install(out_tx, in_rx, 1143);
        assert_eq!(bridge.mss_ceiling("fd00::1".parse().unwrap()), 1143);
        assert_eq!(bridge.mss_ceiling("fd00::2".parse().unwrap()), 1143);
    }
}
