//! `.fips` names in Myco's own URLs.
//!
//! Other apps resolve `<npub>.fips` through the TUN's sentinel resolver
//! (`fips_host::tun`). Myco's own dials never use the system resolver: they
//! resolve in process, through [`fips_host::names::resolve`] or
//! [`mesh_literal_url`], which also teaches the node the peer's key so the
//! first packet finds a route.

pub use fips_host::names::NotReady;
use fips_host::names::Registration;
use std::net::SocketAddr;

/// `url` with a `<npub>.fips` host replaced by its mesh address, registered
/// with the node first ([`fips_host::names::resolve`]); unchanged when the
/// host is anything else. [`NotReady`] when the host is a mesh name but the
/// node has no responder to register it with yet.
pub async fn mesh_literal_url(url: &str) -> Result<String, NotReady> {
    mesh_literal_url_via(url, fips_host::names::responder()).await
}

/// [`mesh_literal_url`] against an explicit responder.
pub(crate) async fn mesh_literal_url_via(
    url: &str,
    responder: Option<SocketAddr>,
) -> Result<String, NotReady> {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return Ok(url.to_string());
    };
    let Some(host) = parsed.host_str().map(str::to_string) else {
        return Ok(url.to_string());
    };
    let Some((ip, registration)) = fips_host::names::resolve_via(&host, responder).await else {
        return Ok(url.to_string());
    };
    if registration == Registration::NoResponder {
        return Err(NotReady);
    }
    if parsed.set_host(Some(&format!("[{ip}]"))).is_err() {
        return Ok(url.to_string());
    }
    Ok(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some_npub() -> String {
        use nostr::ToBech32;
        nostr::Keys::generate().public_key().to_bech32().unwrap()
    }

    /// With a responder that answers, a `.fips` host is rewritten to its mesh
    /// address and every other URL passes through untouched.
    #[tokio::test]
    async fn mesh_literal_url_rewrites_only_fips_hosts() {
        let responder = Some(fake_responder());
        let npub = some_npub();
        let ip = fips_host::names::mesh_addr(&npub).unwrap();
        assert_eq!(
            mesh_literal_url_via(&format!("ws://{npub}.fips:4870"), responder).await,
            Ok(format!("ws://[{ip}]:4870/"))
        );
        assert_eq!(
            mesh_literal_url_via(&format!("http://{npub}.fips:4873/abc?x=1"), responder).await,
            Ok(format!("http://[{ip}]:4873/abc?x=1"))
        );
        assert_eq!(
            mesh_literal_url_via("wss://relay.example/", responder).await,
            Ok("wss://relay.example/".into())
        );
        assert_eq!(
            mesh_literal_url_via("not a url", responder).await,
            Ok("not a url".into())
        );
    }

    /// Before the node has a responder a `.fips` dial is not ready — the
    /// signal a caller uses to leave the peer's backoff alone. Other
    /// hosts don't need the node and pass through.
    #[tokio::test]
    async fn a_fips_dial_without_a_responder_is_not_ready() {
        let npub = some_npub();
        assert_eq!(
            fips_host::names::resolve_via(&format!("{npub}.fips"), None)
                .await
                .map(|(_, r)| r),
            Some(Registration::NoResponder)
        );
        assert_eq!(
            mesh_literal_url_via(&format!("ws://{npub}.fips:4870"), None).await,
            Err(NotReady)
        );
        assert_eq!(
            mesh_literal_url_via("wss://relay.example/", None).await,
            Ok("wss://relay.example/".into())
        );
    }

    /// A stand-in for the node's built-in responder: echoes back whatever it is
    /// sent, with the DNS QR bit set so it reads as a response. Returns the
    /// address it bound to.
    fn fake_responder() -> SocketAddr {
        let sock = std::net::UdpSocket::bind("[::1]:0").expect("bind fake responder");
        let addr = sock.local_addr().expect("local addr");
        std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                if n >= 3 {
                    buf[2] |= 0x80; // QR = response
                }
                let _ = sock.send_to(&buf[..n], from);
            }
        });
        addr
    }
}
