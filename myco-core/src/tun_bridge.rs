//! Myco's one [`fips_host::tun::Bridge`] and [`Pump`], and the policy it
//! plugs into them.
//!
//! The bridge sits between the node's app-owned-TUN channels, Myco's own mesh
//! stack ([`crate::mesh_net`]), always, and the Android `VpnService`'s TUN fd,
//! only while the user lets other apps use the mesh (see `fips_host::tun`).
//! Here Myco adds what is its own: the SOCKS exit ([`crate::socks_exit`]),
//! which takes the TUN's non-mesh packets and its DNS while it is on.
//!
//! Both live in statics, not on `AppRuntime`, so the pump's blocking reads
//! never hold the reducer lock — mirroring the BLE bridge. The node's channel
//! ends are installed when it starts ([`crate::node_hooks`]); the VpnService
//! starts and stops the pump through the `tun_bridge_jni` exports.

use std::sync::OnceLock;

use fips_host::tun::{Bridge, Hooks, Pump};

/// The SOCKS exit, when it is on.
struct MycoTunHooks;

impl Hooks for MycoTunHooks {
    /// Only mesh (`fd00::/8`) traffic belongs on the node. On networks with no
    /// IPv6 internet the VpnService also routes the two IPv6 reachability probe
    /// addresses (see MycoVpnService), which can drag in a stray packet; it is
    /// dropped, unless the SOCKS exit is on, which claims the default routes
    /// precisely to carry such packets.
    fn off_mesh(&self, packet: Vec<u8>) {
        crate::socks_exit::offer(packet);
    }

    /// With the SOCKS exit on, non-`.fips` names are asked through it: the
    /// exit is the phone's way out, and the tunnel claims the routes the
    /// upstream resolvers would take.
    fn relay_dns(&self, query: &[u8]) -> Option<Option<Vec<u8>>> {
        let proxy = crate::socks_exit::proxy()?;
        Some(crate::socks_exit::dns_over_tcp(&proxy, query))
    }
}

/// The process's bridge.
pub(crate) fn bridge() -> &'static Bridge {
    static BRIDGE: OnceLock<Bridge> = OnceLock::new();
    BRIDGE.get_or_init(|| Bridge::new(MycoTunHooks))
}

/// The pump over the VpnService's TUN fd.
pub(crate) fn pump() -> &'static Pump {
    static PUMP: OnceLock<Pump> = OnceLock::new();
    PUMP.get_or_init(|| Pump::new(bridge().clone()))
}
