//! Where Myco plugs its platform bridges into the node's lifecycle, which
//! `fips_host::node::NodeHost` runs.

use fips_host::node::Hooks;

pub(crate) struct MycoHooks;

impl Hooks for MycoHooks {
    /// Hand the node's app-owned ends to the Android bridges before it moves
    /// into its task. The host has no VpnService or radios.
    #[cfg(target_os = "android")]
    fn attach(&self, node: &mut fips::Node) {
        // MSS ceiling from FIPS's effective IPv6 MTU (transport_mtu-77) minus
        // the IPv6+TCP headers — same as the system-TUN path's max_mss.
        let max_mss = node.effective_ipv6_mtu().saturating_sub(60);
        let (tun_outbound_tx, tun_inbound_rx) = node.enable_app_owned_tun();
        crate::tun_bridge::install(tun_outbound_tx, tun_inbound_rx, max_mss);
        // Let Android learn each UDP transport's raw fd once it opens, so
        // every lane can pin its own socket to its own local-only network
        // (the Wi-Fi Aware NDP, the `!FIPS` AP) — otherwise handshake
        // replies are lost to a competing validated default network (e.g.
        // cellular), and worse, a socket pinned to one lane's network
        // cannot reach the other lane's peers at all. Deliveries are
        // labelled with the instance name, so a radio can only ever be
        // handed its own descriptor.
        crate::udp_fd_bridge::install(node.enable_app_owned_udp_fd());
        // Hand this node's BLE radio slot to the JNI bridge. The radio
        // itself belongs to `BleService` and may already be running (it
        // deliberately does not bounce the node when it starts a fresh
        // one), so the bridge installs whatever it is holding into the new
        // slot rather than waiting to be handed a radio.
        crate::ble_bridge_jni::set_radio_slot(node.enable_app_owned_ble_radio());
        // USB accessories opened before this node existed are handed to
        // it now, and later ones go straight to it.
        crate::usb_bridge::install(node.enable_app_owned_usb());
    }

    /// Publish where the built-in `.fips` responder bound, so the TUN pump
    /// can forward queries to it. `None` means the responder never came up
    /// (its bind only warns), and `.fips` then resolves to nothing rather
    /// than to an address the node has no key for.
    fn started(&self, node: &fips::Node) {
        let dns_addr = node.dns_local_addr();
        match dns_addr {
            Some(addr) => tracing::info!(%addr, "fips DNS responder listening"),
            None => tracing::warn!("fips DNS responder is not running; .fips will not resolve"),
        }
        crate::dns_intercept::set_responder_addr(dns_addr);
    }

    /// Withdraw the UDP descriptors, so the radios stop pinning a number that
    /// is about to be closed and may then be reused. Android-only like the
    /// `install` it undoes: on the host the lane registry belongs to the
    /// bridge's own tests, which this would race.
    fn draining(&self) {
        #[cfg(target_os = "android")]
        crate::udp_fd_bridge::withdraw_all();
    }

    /// The responder socket is gone with the node's children. Retracted here,
    /// not at stop: it kept answering for the whole drain.
    fn stopped(&self) {
        crate::dns_intercept::set_responder_addr(None);
    }
}
