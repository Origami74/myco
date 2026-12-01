//! A mesh UDP socket as webrtc-rs sees one: the FIPS host candidate.
//!
//! Handed to each peer connection with `with_udp_sockets`, so ICE offers
//! this node's `fd…` address next to the phone's own interfaces and uses
//! whichever path works — over BLE, Wi-Fi Aware, USB or several hops, with no
//! VPN, because the socket lives on Myco's userspace stack.
//!
//! The socket gives a host candidate only (the fork's `with_udp_sockets`
//! gathers nothing else on it), so nothing here talks to a STUN server.
//! A send to anything off the mesh, or one too big for it, is dropped like a
//! lost datagram rather than failed: the fork only logs a failed send and
//! keeps the socket, and ICE retries what matters anyway.

use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::task::{Context, Poll};

use fips_host::netstack::UdpSocket;
use webrtc::runtime::{AsyncUdpSocket, RecvMeta, Transmit};

#[derive(Debug)]
pub(crate) struct FipsUdp(pub(crate) UdpSocket);

impl FipsUdp {
    fn send_one(&self, to: SocketAddr, payload: &[u8]) {
        if let SocketAddr::V6(to) = to {
            if fips_host::netstack::is_mesh(to.ip()) {
                // Lost like any datagram if the stack stopped.
                let _ = self.0.send_to(payload, to);
            }
        }
    }
}

impl AsyncUdpSocket for FipsUdp {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::V6(self.0.local_addr()))
    }

    fn poll_send(&self, _cx: &mut Context<'_>, transmit: &Transmit<'_>) -> Poll<io::Result<usize>> {
        match transmit.segment_size {
            Some(size) if size > 0 => {
                for chunk in transmit.contents.chunks(size) {
                    self.send_one(transmit.destination, chunk);
                }
            }
            _ => self.send_one(transmit.destination, transmit.contents),
        }
        Poll::Ready(Ok(transmit.contents.len()))
    }

    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if bufs.is_empty() || meta.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let (payload, from) = loop {
            match self.0.poll_recv_from(cx) {
                // Truncated, a datagram is garbage to STUN, DTLS and SCTP alike.
                Poll::Ready(Ok((payload, from))) if payload.len() > bufs[0].len() => {
                    tracing::debug!(
                        "webrtc: dropped a {}-byte datagram from {from}, the buffer holds {}",
                        payload.len(),
                        bufs[0].len()
                    );
                }
                Poll::Ready(Ok(datagram)) => break datagram,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        };
        let len = payload.len();
        bufs[0][..len].copy_from_slice(&payload);
        let mut m = RecvMeta::default();
        m.addr = SocketAddr::V6(from);
        m.len = len;
        // At least 1, or webrtc-rs's de-segmentation divides by zero.
        m.stride = len.max(1);
        m.dst_ip = Some(std::net::IpAddr::V6(*self.0.local_addr().ip()));
        meta[0] = m;
        Poll::Ready(Ok(1))
    }
}
