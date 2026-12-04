//! **Hosting a FIPS node inside an app.**
//!
//! Everything an app needs to run on the FIPS mesh that is not the app
//! itself, kept free of any one app's types so it can be lifted out into its
//! own library. Today it holds:
//!
//! - [`LocalIdentity`] — who an app is on the mesh: the npub and address its
//!   dials and listeners use. Today always the node's own.
//! - [`node`] — the node's lifecycle: the config every embedder needs, start,
//!   a non-blocking stop that drains, and never two nodes at once.
//! - [`netstack`] — a userspace TCP/IP stack over the node's app-owned TUN
//!   channels, so the app's own servers and clients reach the mesh with no
//!   `VpnService` and no system TUN.
//! - [`names`] — `<npub>.fips` names, resolved so the node can route the
//!   first packet, and [`connect`], a TCP connection to `npub:port` on top.
//! - [`control`] — a client for the node's control socket: peer state, and
//!   peers the platform discovered; and [`control::StatusCache`], the node's
//!   status in memory for readers that must not wait on it.
//! - [`tun`] — the system TUN that lets other apps on the device use the
//!   mesh: a bridge between the node, the netstack and the TUN, `.fips` DNS
//!   for those apps, and a native pump over the TUN's fd. The node never
//!   needs it.
//! - [`share`] — one node for several apps, with no VPN: the owner hands
//!   each client app a packet pipe and its ports, and the client runs its own
//!   netstack on it.
//!
//! Where it is headed, so new FIPS plumbing lands here rather than in the app:
//! the platform transports (BLE, Wi-Fi Aware, hotspot,
//! USB), and finding a FIPS node another app on the device already runs and
//! using it instead of starting one ([`share`] is the data plane for that). The open design questions, and what has
//! been settled, are in `docs/open-questions.md` beside this crate.

#[cfg(unix)]
pub mod control;
mod identity;
#[cfg(feature = "node")]
pub mod names;
pub mod netstack;
#[cfg(feature = "node")]
pub mod node;
#[cfg(all(unix, feature = "node"))]
pub mod share;
#[cfg(all(unix, feature = "node"))]
pub mod tun;

pub use identity::LocalIdentity;

/// A TCP connection from `local` to `port` on the node `npub`, over `stack`.
///
/// `local` must be the identity `stack` runs on; any other is refused with
/// [`std::io::ErrorKind::AddrNotAvailable`] before anything is resolved.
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
    local: &LocalIdentity,
    npub: &str,
    port: u16,
) -> std::io::Result<netstack::TcpStream> {
    use std::io::{Error, ErrorKind};
    stack.check_local(local)?;
    let (ip, registration) = names::resolve(&format!("{npub}.fips"))
        .await
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "not an npub"))?;
    if registration == names::Registration::NoResponder {
        return Err(Error::new(ErrorKind::NotConnected, names::NotReady));
    }
    stack
        .connect(local, std::net::SocketAddrV6::new(ip, port, 0, 0))
        .await
}

#[cfg(all(test, feature = "node"))]
mod tests {
    use crate::LocalIdentity;

    fn stack_at(addr: &str) -> crate::netstack::Netstack {
        crate::netstack::Netstack::start(
            crate::netstack::Config::new(addr.parse().unwrap()),
            Box::new(|_| {}),
            &tokio::runtime::Handle::current(),
        )
    }

    /// A name that is not an npub never reaches the stack.
    #[tokio::test]
    async fn connect_refuses_what_is_not_an_npub() {
        let stack = stack_at("fd00::1");
        let me = LocalIdentity::from_parts("npub1me", stack.addr());
        let err = crate::connect(&stack, &me, "npub1notakey", 4873)
            .await
            .expect_err("not an npub");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// An identity the stack does not run on is refused before the name is
    /// even looked at.
    #[tokio::test]
    async fn connect_refuses_an_identity_the_stack_is_not_on() {
        let stack = stack_at("fd00::1");
        let other = LocalIdentity::from_parts("npub1other", "fd00::2".parse().unwrap());
        let err = crate::connect(&stack, &other, "npub1notakey", 4873)
            .await
            .expect_err("not this stack's identity");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrNotAvailable);
    }
}
