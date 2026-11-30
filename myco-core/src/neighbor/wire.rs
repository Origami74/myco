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
//! Sends to one link go over one socket per neighborhood and hop count,
//! in order ([`push`]); subscriptions following one link share one socket
//! per neighborhood ([`follow`]). A one-off pull opens its own.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use nostr::{Event, Filter};
use serde::Deserialize as _;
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

/// The immutable NIP-01 payload shared by every peer in one fan-out. URL,
/// neighborhood, TTL and authentication belong to each exchange, not this body.
/// The transport still needs an owned text frame per socket, but no peer
/// rebuilds the event's JSON tree or re-encodes it.
pub struct PreparedEvent {
    id: String,
    frame: String,
}

impl PreparedEvent {
    pub fn new(event: &Event) -> Self {
        #[cfg(test)]
        EVENT_ENCODINGS.with(|count| count.set(count.get() + 1));
        Self {
            id: event.id.to_hex(),
            // Serialize straight to the frame, without an intermediate JSON tree.
            frame: serde_json::to_string(&("EVENT", event)).expect("a signed event serializes"),
        }
    }
}

/// Send one event into `n` over `link`, with `ttl` hops left for the peer to
/// pass it on. `Ok(true)` when the peer took it. One socket per event:
/// the tests' probe; the data plane sends through [`push`].
#[cfg(test)]
pub async fn send(link: &Link, n: NeighborhoodId, ttl: u8, event: &Event) -> anyhow::Result<bool> {
    send_prepared(link, n, ttl, &PreparedEvent::new(event)).await
}

#[cfg(test)]
pub(super) async fn send_prepared(
    link: &Link,
    n: NeighborhoodId,
    ttl: u8,
    event: &PreparedEvent,
) -> anyhow::Result<bool> {
    let mut last = anyhow::anyhow!("the peer offers no relay");
    for url in relay_urls(link) {
        let attempt = tokio::time::timeout(EXCHANGE_TIMEOUT, async {
            let mut ws = open(link, &scoped(&url, n, ttl)).await?;
            ws.send(Message::Text(event.frame.clone())).await?;
            while let Some(frame) = ws.next().await {
                let Message::Text(text) = frame? else {
                    continue;
                };
                let v: serde_json::Value = serde_json::from_str(&text)?;
                if v[0] == "OK" && v[1] == event.id {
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

/// Events waiting to be sent per link and neighborhood. Past it a push fails
/// at once.
pub const PUSH_QUEUE: usize = 256;
/// Events sent on a push socket and not yet answered.
const PUSH_WINDOW: usize = 32;
/// How long a push socket with nothing to send stays open: short, so it
/// gives its slot of the link's [`MAX_RELAY_SOCKETS`] back soon.
///
/// [`MAX_RELAY_SOCKETS`]: super::link::MAX_RELAY_SOCKETS
const PUSH_IDLE: Duration = Duration::from_secs(2);

/// What a push's caller hears: `Ok(true)` when the peer took the event.
pub type Pushed = Box<dyn FnOnce(anyhow::Result<bool>) + Send>;

/// Send `event` into `n` over `link`, with `ttl` hops left for the peer to
/// pass it on, without waiting: `done` hears how it went.
///
/// Every push to one link in one neighborhood goes over one socket, in
/// order, paced under the peer's frame limit, the next sent before the last
/// is answered. The hop count is the socket's (`ttl` in its URL): a push
/// with another `ttl` waits for what was sent to be answered, then the
/// socket is opened again with it. A socket that fails or is refused (a
/// `429` when the link's sockets are all in use) is opened again with a
/// backoff, and what it had not had answered is sent again, until `within`
/// has passed since the push. The socket closes after [`PUSH_IDLE`] with
/// nothing to send. A peer takes the same event twice as once.
pub fn push(
    link: &Link,
    n: NeighborhoodId,
    ttl: u8,
    event: std::sync::Arc<PreparedEvent>,
    within: Duration,
    done: impl FnOnce(anyhow::Result<bool>) + Send + 'static,
) {
    pusher::push(
        link,
        n,
        pusher::Item {
            event,
            ttl,
            deadline: tokio::time::Instant::now() + within,
            done: Some(Box::new(done)),
        },
    );
}

/// The sockets behind [`push`].
mod pusher {
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};

    use futures_util::{SinkExt as _, StreamExt as _};
    use nostr::Event;
    use tokio::sync::mpsc;
    use tokio::time::Instant;
    use tokio_tungstenite::tungstenite::Message;

    use super::super::id::NeighborhoodId;
    use super::super::link::Link;
    use super::super::service::{FRAMES_PER_SEC, FRAME_BURST};
    use super::{open, relay_urls, scoped, Pushed, Socket, PUSH_IDLE, PUSH_QUEUE, PUSH_WINDOW};

    pub(super) struct Item {
        pub(super) event: Arc<super::PreparedEvent>,
        /// Hops left for the peer to pass it on.
        pub(super) ttl: u8,
        pub(super) deadline: Instant,
        pub(super) done: Option<Pushed>,
    }

    impl Item {
        fn finish(mut self, result: anyhow::Result<bool>) {
            if let Some(done) = self.done.take() {
                done(result);
            }
        }
    }

    /// One socket per link and neighborhood, whatever the hop count: a
    /// link's sockets are few, and one socket keeps its pushes in order.
    type Key = (String, NeighborhoodId);

    struct Pusher {
        id: u64,
        tx: mpsc::Sender<Item>,
        /// The link as last pushed to: a changed offer or key is used on
        /// the next socket.
        link: Arc<Mutex<Link>>,
    }

    static PUSHERS: LazyLock<Mutex<HashMap<Key, Pusher>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn lock() -> std::sync::MutexGuard<'static, HashMap<Key, Pusher>> {
        PUSHERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn push(link: &Link, n: NeighborhoodId, item: Item) {
        let key = (link.id.clone(), n);
        let mut pushers = lock();
        let item = match pushers.get(&key) {
            Some(p) => {
                *p.link.lock().unwrap_or_else(|e| e.into_inner()) = link.clone();
                match p.tx.try_send(item) {
                    Ok(()) => return,
                    Err(mpsc::error::TrySendError::Full(item)) => {
                        drop(pushers);
                        item.finish(Err(anyhow::anyhow!("too many events queued for the peer")));
                        return;
                    }
                    // Ending: a new one takes over.
                    Err(mpsc::error::TrySendError::Closed(item)) => item,
                }
            }
            None => item,
        };
        let (tx, rx) = mpsc::channel(PUSH_QUEUE);
        let _ = tx.try_send(item);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(Mutex::new(link.clone()));
        pushers.insert(
            key.clone(),
            Pusher {
                id,
                tx,
                link: shared.clone(),
            },
        );
        tokio::spawn(run(key, id, shared, rx));
    }

    /// The peer's frame pace, kept with a margin: past it the peer closes
    /// the socket.
    struct Pace {
        tokens: f64,
        at: Instant,
    }

    const RATE: f64 = FRAMES_PER_SEC * 0.9;
    const BURST: f64 = FRAME_BURST * 0.9;

    impl Pace {
        fn new() -> Self {
            Self {
                tokens: BURST,
                at: Instant::now(),
            }
        }

        fn refill(&mut self) {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
            self.tokens = (self.tokens + elapsed * RATE).min(BURST);
            self.at = now;
        }

        /// When the next frame may go.
        fn ready_at(&mut self) -> Instant {
            self.refill();
            if self.tokens >= 1.0 {
                self.at
            } else {
                self.at + std::time::Duration::from_secs_f64((1.0 - self.tokens) / RATE)
            }
        }

        fn take(&mut self) {
            self.refill();
            self.tokens -= 1.0;
        }
    }

    fn backoff(failures: u32) -> std::time::Duration {
        std::time::Duration::from_millis(100)
            .saturating_mul(1u32 << failures.min(5))
            .min(std::time::Duration::from_secs(2))
    }

    /// Fail what is past its deadline, keeping the rest in order.
    fn expire(items: &mut VecDeque<Item>, now: Instant, last: &str) {
        if !items.iter().any(|i| i.deadline <= now) {
            return;
        }
        for item in std::mem::take(items) {
            if item.deadline <= now {
                item.finish(Err(anyhow::anyhow!("not sent in time: {last}")));
            } else {
                items.push_back(item);
            }
        }
    }

    async fn open_any(link: &Link, n: NeighborhoodId, ttl: u8) -> anyhow::Result<Socket> {
        let mut last = anyhow::anyhow!("the peer offers no relay");
        for url in relay_urls(link) {
            match open(link, &scoped(&url, n, ttl)).await {
                Ok(ws) => return Ok(ws),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    async fn next_frame(
        ws: &mut Option<Socket>,
    ) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
        match ws {
            Some(ws) => ws.next().await,
            None => std::future::pending().await,
        }
    }

    /// The socket is gone: what it had not had answered goes first again.
    fn lost(ws: &mut Option<Socket>, todo: &mut VecDeque<Item>, unacked: &mut VecDeque<Item>) {
        *ws = None;
        while let Some(item) = unacked.pop_back() {
            todo.push_front(item);
        }
    }

    /// Own one push socket: send what comes, in order, until nothing has
    /// come for [`PUSH_IDLE`].
    async fn run(key: Key, id: u64, link: Arc<Mutex<Link>>, mut rx: mpsc::Receiver<Item>) {
        let (_, n) = key.clone();
        let mut ws: Option<Socket> = None;
        // The hop count `ws` was opened with.
        let mut ttl = 0u8;
        // Not yet sent, and sent but not answered: together in push order.
        let mut todo: VecDeque<Item> = VecDeque::new();
        let mut unacked: VecDeque<Item> = VecDeque::new();
        let mut pace = Pace::new();
        let mut failures = 0u32;
        let mut retry_at = Instant::now();
        let mut last = String::from("no answer");
        let mut taking = true;
        loop {
            let now = Instant::now();
            expire(&mut todo, now, &last);
            expire(&mut unacked, now, &last);
            let pending = !todo.is_empty() || !unacked.is_empty();
            if !taking && !pending {
                break;
            }
            // The next has another hop count: once all sent is answered,
            // the socket gives way to one opened with it.
            if unacked.is_empty() && todo.front().is_some_and(|i| i.ttl != ttl) {
                if let Some(mut socket) = ws.take() {
                    let _ = socket.close(None).await;
                }
            }
            if ws.is_none() && !todo.is_empty() && retry_at <= now {
                let until = todo.iter().map(|i| i.deadline).min().unwrap_or(now);
                ttl = todo.front().map_or(0, |i| i.ttl);
                let current = link.lock().unwrap_or_else(|e| e.into_inner()).clone();
                match tokio::time::timeout_at(until, open_any(&current, n, ttl)).await {
                    Ok(Ok(socket)) => {
                        ws = Some(socket);
                        pace = Pace::new();
                        failures = 0;
                    }
                    Ok(Err(e)) => {
                        tracing::debug!(link = %current.id, error = %e, "push socket not opened");
                        last = e.to_string();
                        failures = failures.saturating_add(1);
                        retry_at = Instant::now() + backoff(failures);
                    }
                    Err(_) => last = "timed out opening a socket".into(),
                }
                continue;
            }
            let deadline = todo
                .iter()
                .chain(unacked.iter())
                .map(|i| i.deadline)
                .min()
                .unwrap_or(now + PUSH_IDLE);
            let wake = if ws.is_none() && !todo.is_empty() {
                deadline.min(retry_at)
            } else {
                deadline
            };
            let send_at = pace.ready_at();
            tokio::select! {
                item = rx.recv(), if taking && todo.len() + unacked.len() < PUSH_WINDOW => match item {
                    Some(item) => todo.push_back(item),
                    None => taking = false,
                },
                frame = next_frame(&mut ws) => match frame {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                        if v[0] != "OK" {
                            continue;
                        }
                        let Some(at) = unacked.iter().position(|i| v[1] == i.event.id.as_str()) else { continue };
                        if let Some(item) = unacked.remove(at) {
                            item.finish(Ok(v[2].as_bool().unwrap_or(false)));
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        last = "the peer closed the socket".into();
                        lost(&mut ws, &mut todo, &mut unacked);
                    }
                    Some(Err(e)) => {
                        last = e.to_string();
                        lost(&mut ws, &mut todo, &mut unacked);
                    }
                    Some(Ok(_)) => {}
                },
                _ = tokio::time::sleep_until(send_at), if ws.is_some() && todo.front().is_some_and(|i| i.ttl == ttl) => {
                    let Some(item) = todo.pop_front() else { continue };
                    let Some(socket) = ws.as_mut() else {
                        todo.push_front(item);
                        continue;
                    };
                    pace.take();
                    let frame = Message::text(item.event.frame.clone());
                    match socket.send(frame).await {
                        Ok(()) => unacked.push_back(item),
                        Err(e) => {
                            last = e.to_string();
                            todo.push_front(item);
                            lost(&mut ws, &mut todo, &mut unacked);
                        }
                    }
                }
                _ = tokio::time::sleep_until(wake), if pending => {}
                _ = tokio::time::sleep(PUSH_IDLE), if !pending && taking => {
                    // Nothing to send a while: off the list, so the next push
                    // starts afresh; what was queued meanwhile still goes.
                    let mut pushers = lock();
                    if pushers.get(&key).is_some_and(|p| p.id == id) {
                        pushers.remove(&key);
                    }
                }
            }
        }
        if let Some(mut socket) = ws {
            let _ = socket.close(None).await;
        }
    }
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
                        if let Ok(e) = Event::deserialize(&v[2]) {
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
    use serde::Deserialize as _;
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
                            let Ok(event) = Event::deserialize(&v[2]) else { continue };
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
thread_local! {
    pub(super) static EVENT_ENCODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    // tungstenite's handshake callback fixes the closure's large Err type.
    #[allow(clippy::result_large_err)]
    async fn fallback_reuses_payload_but_authenticates_each_url_and_matches_ack_id() {
        use super::super::link::{sign_offer, Links, OfferContent, Service};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("ws://{}", listener.local_addr().unwrap());
        let dir = std::env::temp_dir().join(format!("myco-wire-{}", super::super::id::token()));
        std::fs::create_dir_all(&dir).unwrap();
        let links = Links::open(&dir);
        let peer = nostr::Keys::generate();
        let content = OfferContent {
            services: ["first", "fallback"]
                .into_iter()
                .map(|path| Service {
                    kind: "relay".into(),
                    url: format!("{base}/{path}"),
                    read: true,
                    write: true,
                    own: false,
                })
                .collect(),
        };
        let link = links
            .add_ephemeral(
                &nostr::Keys::generate(),
                sign_offer(&peer, &content, None),
                Default::default(),
                "device",
            )
            .unwrap();
        let n = NeighborhoodId::from_name("fallback");
        let event = nostr::EventBuilder::text_note("escaped \" \\ \n🦀")
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap();
        let id = event.id.to_hex();
        let server = tokio::spawn(async move {
            let mut payloads = Vec::new();
            let mut auths = Vec::new();
            for path in ["first", "fallback"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_hdr_async(
                    stream,
                    |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                     response| {
                        assert_eq!(
                            request.uri().to_string(),
                            format!("/{path}?n={}&ttl=2", n.to_hex())
                        );
                        auths.push(
                            request.headers()["authorization"]
                                .to_str()
                                .unwrap()
                                .to_owned(),
                        );
                        Ok(response)
                    },
                )
                .await
                .unwrap();
                let Message::Text(payload) = ws.next().await.unwrap().unwrap() else {
                    panic!("text EVENT expected")
                };
                payloads.push(payload);
                if path == "first" {
                    ws.send(Message::text("invalid JSON")).await.unwrap();
                } else {
                    ws.send(Message::text(
                        serde_json::json!(["OK", "wrong-id", true, ""]).to_string(),
                    ))
                    .await
                    .unwrap();
                    ws.send(Message::text(
                        serde_json::json!(["OK", id, false, "denied"]).to_string(),
                    ))
                    .await
                    .unwrap();
                }
            }
            (payloads, auths)
        });
        EVENT_ENCODINGS.with(|count| count.set(0));
        assert!(
            !send(&link, n, 2, &event).await.unwrap(),
            "only the matching negative ACK counts"
        );
        let (payloads, auths) = server.await.unwrap();
        assert_eq!(payloads[0], payloads[1]);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&payloads[0]).unwrap(),
            serde_json::json!(["EVENT", event])
        );
        assert_ne!(
            auths[0], auths[1],
            "fallback must get fresh URL-bound link authentication"
        );
        assert_eq!(EVENT_ENCODINGS.with(|count| count.get()), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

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
