//! **Hosting a FIPS node inside an app.**
//!
//! Everything an app needs to run on the FIPS mesh that is not the app
//! itself, kept free of any one app's types so it can be lifted out into its
//! own library. Today it holds:
//!
//! - [`node`] — the node's lifecycle: the config every embedder needs, start,
//!   a non-blocking stop that drains, and never two nodes at once.
//! - [`netstack`] — a userspace TCP/IP stack over the node's app-owned TUN
//!   channels, so the app's own servers and clients reach the mesh with no
//!   `VpnService` and no system TUN.
//! - [`names`] — `<npub>.fips` names, resolved so the node can route the
//!   first packet, and [`connect`], a TCP connection to `npub:port` on top.
//! - [`control`] — a client for the node's control socket: peer state, and
//!   peers the platform discovered.
//!
//! Where it is headed, so new FIPS plumbing lands here rather than in the app:
//! the platform transports (BLE, Wi-Fi Aware, hotspot,
//! USB), finding a FIPS node another app on the device already runs and using
//! it instead of starting one, and the system-wide TUN that lets other apps
//! use the mesh.

#[cfg(unix)]
pub mod control;
#[cfg(feature = "node")]
pub mod names;
pub mod netstack;
#[cfg(feature = "node")]
pub mod node;

/// A TCP connection to `port` on the node `npub`, over `stack`.
///
/// Registers the name with the node first ([`names::resolve`]), so the first
/// packet finds a route even to a peer that is not a direct neighbour. Fails
/// with [`std::io::ErrorKind::InvalidInput`] for a string that is not an npub,
/// and with [`std::io::ErrorKind::NotConnected`] (wrapping
/// [`names::NotReady`]) before the node is up; anything else is the dial's
/// own error.
#[cfg(feature = "node")]
pub async fn connect(
    stack: &netstack::Netstack,
    npub: &str,
    port: u16,
) -> std::io::Result<netstack::TcpStream> {
    use std::io::{Error, ErrorKind};
    let (ip, registration) = names::resolve(&format!("{npub}.fips"))
        .await
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "not an npub"))?;
    if registration == names::Registration::NoResponder {
        return Err(Error::new(ErrorKind::NotConnected, names::NotReady));
    }
    stack
        .connect(std::net::SocketAddrV6::new(ip, port, 0, 0))
        .await
}

#[cfg(all(test, feature = "node"))]
mod tests {
    /// A name that is not an npub never reaches the stack.
    #[tokio::test]
    async fn connect_refuses_what_is_not_an_npub() {
        let stack = crate::netstack::Netstack::start(
            crate::netstack::Config::new("fd00::1".parse().unwrap()),
            Box::new(|_| {}),
            &tokio::runtime::Handle::current(),
        );
        let err = crate::connect(&stack, "npub1notakey", 4873)
            .await
            .expect_err("not an npub");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
}
