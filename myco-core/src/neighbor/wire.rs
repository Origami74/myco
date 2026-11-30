//! Neighborhood traffic over links: a NIP-01 relay per link and neighborhood.
//!
//! ```text
//! ws://<base>/nh/{pk}/relay?n=<neighborhood id>&ttl=<hops>
//!   Authorization: NIP-98 by the peer's link key, `u` = the URL in http form
//! ```
//!
//! The server side admits only a link that carries `n`, then speaks plain
//! NIP-01 scoped to that neighborhood: `REQ` answers from its view, `EVENT`
//! is accepted into it and passed on to the other links carrying it while
//! `ttl` lasts. A `REQ` stays open after `EOSE`: new events in the
//! neighborhood that match it follow until `CLOSE` or the socket ends. The
//! client side is the same thing dialled: send one event, pull a backlog
//! until `EOSE`, or follow a subscription for as long as it is wanted.
//!
//! One connection per exchange for now. Links carry little until they carry
//! a lot; a pool per link can come when they do.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use nostr::{Event, Filter};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::Message;

use super::id::NeighborhoodId;
use super::link::{http_auth, Link};

/// How long one send or pull may take end to end.
pub const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(20);
/// The largest message or frame read from a peer's relay.
pub const MAX_MESSAGE: usize = 64 * 1024;
/// The most events one pull takes from a peer.
pub const MAX_PULL_EVENTS: usize = 2000;

/// The relay URLs a link's peer offers, most preferred first: FIPS first,
/// as it needs no internet. Only ones this device may dial: a mesh peer or
/// a public host, never its own network (see [`crate::http::may_dial_peer`]).
pub fn relay_urls(link: &Link) -> Vec<String> {
    let mut urls: Vec<String> = link
        .services()
        .into_iter()
        .filter(|s| s.kind == "relay")
        .map(|s| s.url)
        .filter(|u| dialable(u))
        .collect();
    urls.sort_by_key(|u| !u.contains(".fips"));
    urls.truncate(super::service::MAX_LINK_URLS);
    urls
}

/// Whether a peer-supplied relay URL may be dialled, judged in http form.
fn dialable(url: &str) -> bool {
    reqwest::Url::parse(&signed_form(url))
        .map_err(|e| e.to_string())
        .and_then(|u| crate::http::may_dial_peer(&u))
        .inspect_err(|why| tracing::debug!(url, why, "peer relay URL not dialled"))
        .is_ok()
}

/// The URL for neighborhood `n` with `ttl` hops on a relay URL.
pub fn scoped(url: &str, n: NeighborhoodId, ttl: u8) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}n={}&ttl={ttl}", n.to_hex())
}

/// The URL NIP-98 signs for a WebSocket: the same URL in http form.
pub fn signed_form(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("ws://") {
        format!("http://{rest}")
    } else if let Some(rest) = url.strip_prefix("wss://") {
        format!("https://{rest}")
    } else {
        url.to_string()
    }
}

type Socket = tokio_tungstenite::WebSocketStream<crate::mesh_net::MeshStream>;

/// Open a link-signed WebSocket to `url`.
pub(super) async fn open(link: &Link, url: &str) -> anyhow::Result<Socket> {
    if !dialable(url) {
        anyhow::bail!("{url}: not dialled");
    }
    let auth = http_auth(&link.keys(), "GET", &signed_form(url), &[]);
    let target = if url.contains(".fips") {
        crate::dns_intercept::mesh_literal_url(url)
            .await
            .map_err(|_| anyhow::anyhow!("the mesh is not up yet"))?
    } else {
        url.to_string()
    };
    let parsed = reqwest::Url::parse(&target)?;
    let host = parsed
        .host_str()
        .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string())
        .ok_or_else(|| anyhow::anyhow!("no host in {url}"))?;
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("no port in {url}"))?;
    let addr = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => std::net::SocketAddr::new(ip, port),
        Err(_) => {
            // Judged on what the name resolves to, the address then dialled:
            // a name that rebinds to this device's network is refused.
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await?
                .collect();
            if addrs.iter().any(|a| !crate::http::may_connect_peer(a.ip())) {
                anyhow::bail!("{host}: resolves outside the mesh and the public internet");
            }
            addrs
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("{host} does not resolve"))?
        }
    };
    if !crate::http::may_connect_peer(addr.ip()) {
        anyhow::bail!("{url}: not dialled");
    }
    let stream = crate::mesh_net::dial(addr).await?;
    let mut request = target.into_client_request()?;
    request.headers_mut().insert("authorization", auth.parse()?);
    let (ws, _) =
        tokio_tungstenite::client_async_with_config(request, stream, Some(client_config())).await?;
    Ok(ws)
}

/// What a peer's relay may send us: messages and frames of at most
/// [`MAX_MESSAGE`].
fn client_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
        max_message_size: Some(MAX_MESSAGE),
        max_frame_size: Some(MAX_MESSAGE),
        ..Default::default()
    }
}

/// Send one event into `n` over `link`, with `ttl` hops left for the peer to
/// pass it on. `Ok(true)` when the peer took it.
pub async fn send(link: &Link, n: NeighborhoodId, ttl: u8, event: &Event) -> anyhow::Result<bool> {
    let mut last = anyhow::anyhow!("the peer offers no relay");
    for url in relay_urls(link) {
        let attempt = tokio::time::timeout(EXCHANGE_TIMEOUT, async {
            let mut ws = open(link, &scoped(&url, n, ttl)).await?;
            ws.send(Message::text(
                serde_json::json!(["EVENT", event]).to_string(),
            ))
            .await?;
            while let Some(frame) = ws.next().await {
                let Message::Text(text) = frame? else {
                    continue;
                };
                let v: serde_json::Value = serde_json::from_str(&text)?;
                if v[0] == "OK" && v[1] == event.id.to_hex() {
                    let _ = ws.close(None).await;
                    return Ok(v[2].as_bool().unwrap_or(false));
                }
            }
            anyhow::Ok(false)
        })
        .await;
        match attempt {
            Ok(Ok(took)) => return Ok(took),
            Ok(Err(e)) => last = e,
            Err(_) => last = anyhow::anyhow!("{url}: timed out"),
        }
    }
    Err(last)
}

/// Pull what the peer holds in `n` matching `filters`, until `EOSE`.
pub async fn pull(
    link: &Link,
    n: NeighborhoodId,
    filters: &[Filter],
) -> anyhow::Result<Vec<Event>> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    pull_into(link, n, filters, tx).await?;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    Ok(events)
}

/// As [`pull`], streaming: each verified event goes to `tx` the moment it
/// arrives, not at `EOSE`. Returns how many were sent; at most
/// [`MAX_PULL_EVENTS`] are read.
pub async fn pull_into(
    link: &Link,
    n: NeighborhoodId,
    filters: &[Filter],
    tx: tokio::sync::mpsc::UnboundedSender<Event>,
) -> anyhow::Result<usize> {
    let mut last = anyhow::anyhow!("the peer offers no relay");
    for url in relay_urls(link) {
        let attempt = tokio::time::timeout(EXCHANGE_TIMEOUT, async {
            let mut ws = open(link, &scoped(&url, n, 0)).await?;
            let mut req = vec![serde_json::json!("REQ"), serde_json::json!("pull")];
            req.extend(
                filters
                    .iter()
                    .map(|f| serde_json::to_value(f).unwrap_or_default()),
            );
            ws.send(Message::text(serde_json::Value::Array(req).to_string()))
                .await?;
            let mut sent = 0usize;
            let mut read = 0usize;
            while let Some(frame) = ws.next().await {
                let Message::Text(text) = frame? else {
                    continue;
                };
                let v: serde_json::Value = serde_json::from_str(&text)?;
                match v[0].as_str() {
                    Some("EVENT") => {
                        read += 1;
                        if read > MAX_PULL_EVENTS {
                            tracing::debug!(url, "pull cut at {MAX_PULL_EVENTS} events");
                            break;
                        }
                        if let Ok(e) = serde_json::from_value::<Event>(v[2].clone()) {
                            if e.verify().is_ok() && tx.send(e).is_ok() {
                                sent += 1;
                            }
                        }
                    }
                    Some("EOSE") | Some("CLOSED") => break,
                    _ => {}
                }
            }
            let _ = ws.close(None).await;
            anyhow::Ok(sent)
        })
        .await;
        match attempt {
            Ok(Ok(sent)) => return Ok(sent),
            Ok(Err(e)) => last = e,
            Err(_) => last = anyhow::anyhow!("{url}: timed out"),
        }
    }
    Err(last)
}

/// Hold a subscription open on the peer: what it holds in `n` matching
/// `filters`, then whatever it gets later, each verified event to `tx` as it
/// arrives. Returns when the peer or the network ends it, or `tx` is closed.
/// `on_open` is called once the subscription is up.
///
/// Every subscription following one link in one neighborhood shares a
/// socket: each is its own `REQ` on it ([`SUBS_PER_SOCKET`] at most, a
/// second socket past that). A peer allows only a few sockets per link, and
/// a napplet following a neighborhood several ways at once (a lobby, a
/// leaderboard, a call's signaling) would otherwise use them up and be
/// refused (`429`), as well as paying a socket setup each.
///
/// A follower that falls [`SUB_BEHIND`] behind is dropped with an error
/// rather than holding up the others on its socket; so is one the peer
/// refuses or closes (`CLOSED`). Either way the caller is told, to try
/// again.
pub async fn follow(
    link: &Link,
    n: NeighborhoodId,
    filters: &[Filter],
    tx: tokio::sync::mpsc::Sender<Event>,
    on_open: impl FnOnce(),
) -> anyhow::Result<()> {
    let id = shared::next_id();
    let ended_early = || anyhow::anyhow!("the link's socket ended");
    // A socket can end between being picked and taking us: another is
    // tried, a few times.
    for _ in 0..3 {
        let hub = shared::hub(link, n);
        let (opened_tx, opened) = tokio::sync::oneshot::channel();
        let (ended_tx, ended) = tokio::sync::oneshot::channel();
        let added = hub.cmds.send(shared::Cmd::Add {
            id,
            filters: filters.to_vec(),
            tx: tx.clone(),
            opened: opened_tx,
            ended: ended_tx,
        });
        if added.is_err() {
            hub.retire();
            continue;
        }
        let _leave = shared::Leave {
            hub: hub.clone(),
            id,
        };
        let mut ended = ended;
        // Both dropped unanswered: the socket ended before it took us.
        tokio::select! {
            up = opened => {
                if up.is_err() {
                    match ended.await {
                        Ok(result) => return result.map_err(|e| anyhow::anyhow!(e)),
                        Err(_) => continue,
                    }
                }
            }
            result = &mut ended => match result {
                Ok(result) => return result.map_err(|e| anyhow::anyhow!(e)),
                Err(_) => continue,
            },
        }
        on_open();
        return match ended.await {
            Ok(result) => result.map_err(|e| anyhow::anyhow!(e)),
            Err(_) => Err(ended_early()),
        };
    }
    Err(ended_early())
}

/// Most `REQ`s one socket carries. The peer takes 16.
pub const SUBS_PER_SOCKET: usize = 16;
/// How far (in bytes of events) one follower may fall behind its socket
/// before it is dropped. Above a peer's whole backlog
/// ([`super::data::MAX_LINK_BACKLOG`] events) of ordinary size, so only a
/// follower that has stopped keeping up is dropped.
pub const SUB_BEHIND: usize = 16 * 1024 * 1024;

/// End every shared follow socket to `link`, as a dropped connection would.
#[cfg(test)]
pub fn drop_follow_sockets(link: &Link) {
    shared::drop_all(link);
}

/// The shared sockets behind [`follow`].
mod shared {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};

    use futures_util::{SinkExt as _, StreamExt as _};
    use nostr::{Event, Filter};
    use tokio::sync::{mpsc, oneshot};
    use tokio_tungstenite::tungstenite::Message;

    use super::super::id::NeighborhoodId;
    use super::super::link::Link;
    use super::{open, relay_urls, scoped, EXCHANGE_TIMEOUT, SUBS_PER_SOCKET, SUB_BEHIND};

    pub(super) enum Cmd {
        Add {
            id: u64,
            filters: Vec<Filter>,
            tx: mpsc::Sender<Event>,
            /// Fired once the `REQ` is on an open socket.
            opened: oneshot::Sender<()>,
            /// Fired when the subscription ends: `Ok` for an orderly end.
            /// Dropped unanswered if the socket ended before taking it.
            ended: oneshot::Sender<Result<(), String>>,
        },
        /// The follower left: its place on the socket is free.
        Remove(u64),
        /// The follower's receiver is gone: close its `REQ`.
        Gone(u64),
        /// End the socket, as a dropped connection would.
        #[cfg(test)]
        Drop,
    }

    /// One shared socket to one link, in one neighborhood.
    pub(super) struct Hub {
        key: (String, NeighborhoodId),
        pub(super) cmds: mpsc::UnboundedSender<Cmd>,
        /// Places taken: followers that joined and have not left. Changed
        /// only under [`HUBS`]' lock, with `dead`.
        subs: AtomicUsize,
        dead: AtomicBool,
    }

    impl Hub {
        /// Take this socket off the list: no new subscription joins it.
        pub(super) fn retire(&self) {
            let mut hubs = lock();
            self.retire_locked(&mut hubs);
        }

        fn retire_locked(&self, hubs: &mut Hubs) {
            self.dead.store(true, Ordering::SeqCst);
            if let Some(list) = hubs.get_mut(&self.key) {
                list.retain(|h| !std::ptr::eq(Arc::as_ptr(h), self));
                if list.is_empty() {
                    hubs.remove(&self.key);
                }
            }
        }

        /// Give back one place. `true` when it was the last: the hub is
        /// retired in the same step, so no one picks it as it ends.
        fn release(&self) -> bool {
            let mut hubs = lock();
            let left = self.subs.load(Ordering::SeqCst).saturating_sub(1);
            self.subs.store(left, Ordering::SeqCst);
            if left == 0 {
                self.retire_locked(&mut hubs);
            }
            left == 0
        }
    }

    /// Leaves the hub when the follower goes, however it goes.
    pub(super) struct Leave {
        pub(super) hub: Arc<Hub>,
        pub(super) id: u64,
    }

    impl Drop for Leave {
        fn drop(&mut self) {
            let _ = self.hub.cmds.send(Cmd::Remove(self.id));
        }
    }

    type Hubs = HashMap<(String, NeighborhoodId), Vec<Arc<Hub>>>;
    static HUBS: LazyLock<Mutex<Hubs>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn lock() -> std::sync::MutexGuard<'static, Hubs> {
        HUBS.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn next_id() -> u64 {
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    /// A socket to `link` in `n` with room for one more subscription, made
    /// if there is none. The place is taken at once, so concurrent callers
    /// do not all crowd onto one.
    pub(super) fn hub(link: &Link, n: NeighborhoodId) -> Arc<Hub> {
        let key = (link.id.clone(), n);
        let mut hubs = lock();
        let list = hubs.entry(key.clone()).or_default();
        if let Some(hub) = list.iter().find(|h| {
            !h.dead.load(Ordering::SeqCst) && h.subs.load(Ordering::SeqCst) < SUBS_PER_SOCKET
        }) {
            hub.subs.fetch_add(1, Ordering::SeqCst);
            return hub.clone();
        }
        let (cmds, rx) = mpsc::unbounded_channel();
        let hub = Arc::new(Hub {
            key,
            cmds,
            subs: AtomicUsize::new(1),
            dead: AtomicBool::new(false),
        });
        list.push(hub.clone());
        tokio::spawn(run(hub.clone(), link.clone(), n, rx));
        hub
    }

    #[cfg(test)]
    pub(super) fn drop_all(link: &Link) {
        for ((id, _), list) in lock().iter() {
            if *id == link.id {
                for hub in list {
                    let _ = hub.cmds.send(Cmd::Drop);
                }
            }
        }
    }

    /// One follower on the socket. Its events go through its own forwarder,
    /// so one slow follower never holds up the socket or the others.
    struct Sub {
        fwd: mpsc::UnboundedSender<(Event, usize)>,
        /// Bytes handed to the forwarder and not yet taken by the follower.
        behind: Arc<AtomicUsize>,
        ended: oneshot::Sender<Result<(), String>>,
    }

    /// Hand each event on to `tx` as the follower takes it; say `Gone` when
    /// its receiver is dropped.
    fn forwarder(
        id: u64,
        tx: mpsc::Sender<Event>,
        cmds: mpsc::UnboundedSender<Cmd>,
        behind: Arc<AtomicUsize>,
    ) -> mpsc::UnboundedSender<(Event, usize)> {
        let (fwd, mut rx) = mpsc::unbounded_channel::<(Event, usize)>();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    next = rx.recv() => match next {
                        Some((event, bytes)) => {
                            let taken = tx.send(event).await.is_ok();
                            behind.fetch_sub(bytes, Ordering::SeqCst);
                            if !taken {
                                break;
                            }
                        }
                        // The socket let it go.
                        None => return,
                    },
                    _ = tx.closed() => break,
                }
            }
            let _ = cmds.send(Cmd::Gone(id));
        });
        fwd
    }

    fn req(id: u64, filters: &[Filter]) -> Message {
        let mut req = vec![
            serde_json::json!("REQ"),
            serde_json::json!(format!("s{id}")),
        ];
        req.extend(
            filters
                .iter()
                .map(|f| serde_json::to_value(f).unwrap_or_default()),
        );
        Message::text(serde_json::Value::Array(req).to_string())
    }

    fn close(key: &str) -> Message {
        Message::text(serde_json::json!(["CLOSE", key]).to_string())
    }

    /// Own one socket: open it, put each subscription on it, route what
    /// comes back by subscription id, and end every subscription with it.
    /// Whenever a subscription leaves for a reason of ours, its `REQ` is
    /// closed on the peer, so the peer never holds one nobody reads.
    async fn run(
        hub: Arc<Hub>,
        link: Link,
        n: NeighborhoodId,
        mut cmds: mpsc::UnboundedReceiver<Cmd>,
    ) {
        let mut ws = None;
        let mut last = String::from("the peer offers no relay");
        for url in relay_urls(&link) {
            match tokio::time::timeout(EXCHANGE_TIMEOUT, open(&link, &scoped(&url, n, 0))).await {
                Ok(Ok(socket)) => {
                    ws = Some(socket);
                    break;
                }
                Ok(Err(e)) => last = e.to_string(),
                Err(_) => last = format!("{url}: timed out"),
            }
        }
        let Some(mut ws) = ws else {
            hub.retire();
            // Everyone who asked to join hears why it failed.
            cmds.close();
            while let Some(cmd) = cmds.recv().await {
                if let Cmd::Add { ended, .. } = cmd {
                    let _ = ended.send(Err(last.clone()));
                }
            }
            return;
        };
        let mut subs: HashMap<String, Sub> = HashMap::new();
        let outcome: Result<(), String> = loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(Cmd::Add { id, filters, tx, opened, ended }) => {
                        if let Err(e) = ws.send(req(id, &filters)).await {
                            let _ = ended.send(Err(e.to_string()));
                            break Err(e.to_string());
                        }
                        let _ = opened.send(());
                        let behind = Arc::new(AtomicUsize::new(0));
                        let fwd = forwarder(id, tx, hub.cmds.clone(), behind.clone());
                        subs.insert(format!("s{id}"), Sub { fwd, behind, ended });
                    }
                    Some(Cmd::Remove(id)) => {
                        let key = format!("s{id}");
                        if let Some(sub) = subs.remove(&key) {
                            let _ = sub.ended.send(Ok(()));
                            let _ = ws.send(close(&key)).await;
                        }
                        if hub.release() {
                            break Ok(());
                        }
                    }
                    Some(Cmd::Gone(id)) => {
                        let key = format!("s{id}");
                        if let Some(sub) = subs.remove(&key) {
                            let _ = sub.ended.send(Ok(()));
                            let _ = ws.send(close(&key)).await;
                        }
                    }
                    #[cfg(test)]
                    Some(Cmd::Drop) => break Err("dropped".into()),
                    None => break Ok(()),
                },
                frame = ws.next() => {
                    let text = match frame {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Close(_))) | None => break Err("the peer closed the socket".into()),
                        Some(Ok(_)) => continue,
                        Some(Err(e)) => break Err(e.to_string()),
                    };
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                    let Some(key) = v[1].as_str() else { continue };
                    match v[0].as_str() {
                        Some("EVENT") => {
                            let Some(sub) = subs.get(key) else { continue };
                            let Ok(event) = serde_json::from_value::<Event>(v[2].clone()) else { continue };
                            if event.verify().is_err() {
                                continue;
                            }
                            let bytes = text.len();
                            // Never waits on one follower: past its allowance
                            // it is dropped, to follow again from the backlog.
                            let why = if sub.behind.load(Ordering::SeqCst) + bytes > SUB_BEHIND {
                                Some(Err("fell behind the peer".to_string()))
                            } else {
                                sub.behind.fetch_add(bytes, Ordering::SeqCst);
                                sub.fwd.send((event, bytes)).err().map(|_| Ok(()))
                            };
                            if let Some(why) = why {
                                if let Some(sub) = subs.remove(key) {
                                    tracing::debug!(link = %link.id, ?why, "follower dropped");
                                    let _ = sub.ended.send(why);
                                    let _ = ws.send(close(key)).await;
                                }
                            }
                        }
                        // The peer refused or ended it: the follower hears so,
                        // to try again (on another socket if this one is full).
                        Some("CLOSED") => {
                            if let Some(sub) = subs.remove(key) {
                                let reason = v[2].as_str().unwrap_or_default();
                                let _ = sub.ended.send(Err(format!("closed by the peer: {reason}")));
                            }
                        }
                        _ => {}
                    }
                }
            }
        };
        hub.retire();
        let _ = ws.close(None).await;
        for (_, sub) in subs.drain() {
            let _ = sub.ended.send(outcome.clone());
        }
        // Anyone who queued a join meanwhile is dropped unanswered: `follow`
        // takes that as its cue to try another socket.
        cmds.close();
        while cmds.recv().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_scoped_and_signed_in_http_form() {
        let n = NeighborhoodId::from_name("x");
        let u = scoped("ws://a.fips:4873/nh/pk/relay", n, 2);
        assert_eq!(
            u,
            format!("ws://a.fips:4873/nh/pk/relay?n={}&ttl=2", n.to_hex())
        );
        assert_eq!(signed_form(&u), u.replacen("ws://", "http://", 1));
        assert_eq!(signed_form("wss://r.example/x"), "https://r.example/x");
    }

    #[test]
    fn only_mesh_and_public_relay_urls_are_dialled() {
        use super::super::link::{sign_offer, Links, OfferContent, Service};
        let d = std::env::temp_dir().join(format!("myco-wire-{}", super::super::id::token()));
        std::fs::create_dir_all(&d).unwrap();
        let links = Links::open(&d);
        let relay = |url: &str| Service {
            kind: "relay".into(),
            url: url.into(),
            read: true,
            write: true,
            own: false,
        };
        let npub = {
            use nostr::nips::nip19::ToBech32;
            nostr::Keys::generate().public_key().to_bech32().unwrap()
        };
        let fips = format!("ws://{npub}.fips:4873/nh/x/relay");
        let offered = [
            "ws://8.8.8.8:4873/nh/x/relay",
            "ws://[fd12::1]:4873/nh/x/relay",
            "wss://relay.example.com/nh/x/relay",
            fips.as_str(),
            // Refused: this device's networks and the reserved ranges.
            "ws://10.0.0.1:4873/",
            "ws://172.16.3.4:4873/",
            "ws://192.168.1.1:4873/",
            "ws://100.64.0.1:4873/",
            "ws://169.254.1.1:4873/",
            "ws://0.0.0.0:4873/",
            "ws://255.255.255.255:4873/",
            "ws://224.0.0.1:4873/",
            "ws://192.0.2.1:4873/",
            "ws://[fe80::1]:4873/",
            "ws://[fc00::1]:4873/",
            "ws://[::]:4873/",
            "ws://[ff02::1]:4873/",
            "ws://[2001:db8::1]:4873/",
            "ws://[::ffff:10.0.0.1]:4873/",
            "ws://[::ffff:192.168.0.1]:4873/",
            "ws://router.lan:4873/",
            "ws://intranet/",
            "ws://user:pw@relay.example.com/",
            "file:///etc/passwd",
        ];
        let content = OfferContent {
            services: offered.iter().map(|u| relay(u)).collect(),
        };
        let peer = nostr::Keys::generate();
        let link = links
            .add_ephemeral(
                &nostr::Keys::generate(),
                sign_offer(&peer, &content, None),
                Default::default(),
                "device",
            )
            .unwrap();
        assert_eq!(
            relay_urls(&link),
            [
                fips.as_str(),
                "ws://8.8.8.8:4873/nh/x/relay",
                "ws://[fd12::1]:4873/nh/x/relay",
                "wss://relay.example.com/nh/x/relay",
            ]
        );
    }
}
