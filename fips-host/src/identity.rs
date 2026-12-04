//! **Who an app is on the mesh**: the npub and mesh address its sockets use.
//!
//! Today a node has one identity and every app on it uses that one. Later
//! fips will give a node extra identities, each with its own npub and mesh
//! address, so that each app on a shared node can have its own. Every call
//! that dials or listens for an app takes a [`LocalIdentity`] now, so moving
//! an app onto its own identity changes the handle it passes, not the API.
//!
//! The handle holds no keys. It names an identity the node already has; it
//! does not prove anything to anyone.

use std::net::Ipv6Addr;
use std::sync::Arc;

/// One identity on the node: an npub and the mesh address derived from it.
/// Cheap to clone.
///
/// Today the only one there is comes from the node itself
/// ([`LocalIdentity::of_node`]). A [`crate::netstack::Netstack`] runs on one
/// address and refuses a handle for any other.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocalIdentity {
    npub: Arc<str>,
    addr: Ipv6Addr,
}

impl LocalIdentity {
    /// An identity from its parts, taken as given: nothing checks that `addr`
    /// is `npub`'s mesh address. For tests and for builds without the `node`
    /// feature; otherwise use [`Self::of_node`] or [`Self::from_npub`].
    pub fn from_parts(npub: impl Into<Arc<str>>, addr: Ipv6Addr) -> Self {
        Self {
            npub: npub.into(),
            addr,
        }
    }

    /// The node's own identity.
    #[cfg(feature = "node")]
    pub fn of_node(node: &fips::Node) -> Self {
        Self {
            npub: node.npub().into(),
            addr: fips::fips_core::identity::Ipv6Address::from_node_addr(node.node_addr())
                .to_ipv6(),
        }
    }

    /// The identity of `npub`, its address derived from the key; `None` if
    /// it is not a valid npub.
    #[cfg(feature = "node")]
    pub fn from_npub(npub: &str) -> Option<Self> {
        Some(Self {
            addr: crate::names::mesh_addr(npub)?,
            npub: npub.into(),
        })
    }

    /// The identity's npub.
    pub fn npub(&self) -> &str {
        &self.npub
    }

    /// The identity's mesh address: the local address of its sockets.
    pub fn addr(&self) -> Ipv6Addr {
        self.addr
    }
}

impl std::fmt::Display for LocalIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.npub, self.addr)
    }
}

#[cfg(all(test, feature = "node"))]
mod tests {
    use super::*;

    const NPUB: &str = "npub1mqelkzqp4659fws35h2wvr7z9caka5ml8qddj3ssnwaulwpxdd9sdc3esw";

    /// The node's handle names the node's npub and the address that npub
    /// derives, the same one `names` computes for a dial to it.
    #[test]
    fn the_nodes_identity_is_its_npub_and_mesh_address() {
        let node = fips::Node::new(fips::Config::new()).unwrap();
        let me = LocalIdentity::of_node(&node);
        assert_eq!(me.npub(), node.npub());
        assert_eq!(Some(me.addr()), crate::names::mesh_addr(&node.npub()));
        assert_eq!(LocalIdentity::from_npub(&node.npub()), Some(me));
    }

    #[test]
    fn from_npub_refuses_what_is_not_an_npub() {
        assert!(LocalIdentity::from_npub("npub1notakey").is_none());
        let id = LocalIdentity::from_npub(NPUB).unwrap();
        assert_eq!(id.npub(), NPUB);
    }
}
