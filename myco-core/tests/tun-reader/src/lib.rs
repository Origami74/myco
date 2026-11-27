//! Small host harness: the pump and bridge (including their tests) are real
//! production source. Only unrelated DNS, mesh routing and MSS are stubbed.
#![allow(dead_code)]
#[path = "../../../src/tun_bridge.rs"]
mod tun_bridge;
#[path = "../../../src/tun_pump.rs"]
mod tun_pump;

extern crate self as fips;
pub mod ipv6tun {
    pub mod tcp_mss {
        pub fn clamp_tcp_mss(_: &mut [u8], _: u16) {}
    }
}
mod dns_intercept {
    pub enum Dns {
        Forwarded,
        NotOurs,
    }
    pub fn handle_query(_: &[u8]) -> Dns {
        Dns::NotOurs
    }
}
mod socks_exit {
    pub fn offer(_: Vec<u8>) {}
}
mod mesh_net {
    pub struct Stack;
    pub fn stack() -> Option<Stack> {
        None
    }
    impl Stack {
        pub fn offer(&self, packet: Vec<u8>) -> Result<(), Vec<u8>> {
            Err(packet)
        }
    }
}
