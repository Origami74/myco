//! NAP-CVM's relays: ContextVM traffic over the shared internet relay pool.
//!
//! The runtime decides what to send and to which relays
//! (`myco_napplet_runtime::nap::cvm`); this is only the carrying. Every relay
//! goes through [`crate::relay_pool`] — one socket per relay, shared with the
//! rest of Myco — under the same two rules as every other dial a napplet
//! causes: nothing while the user has the internet off, and no relay whose
//! name resolves to this device or its LAN ([`crate::outbox::dials_public`]).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use myco_napplet_runtime::{CvmListen, CvmRelays, Direction, OutboxResolver, RelayLane, Signer};
use nostr::{Event, Filter};
use tokio::sync::mpsc;

/// Where ContextVM servers announce themselves and listen by default.
pub(crate) const DEFAULT_RELAYS: &[&str] = &["wss://relay.contextvm.org"];

/// The most relays discovery reads: the defaults first, then the user's.
const MAX_DISCOVERY_RELAYS: usize = 8;

/// How long `listen` waits for a relay to say its subscription is live
/// before letting the first request go anyway.
const LISTEN_READY: Duration = Duration::from_secs(5);

/// Back-off between a failed listen and the next attempt on that relay.
const RELISTEN_AFTER: Duration = Duration::from_secs(5);

pub(crate) struct PoolCvmRelays {
    content: Arc<crate::content::Content>,
    /// The user, whose own relays discovery reads too.
    signer: Arc<dyn Signer>,
    /// Where the user's relays come from: their NIP-65 list, as the outbox
    /// holds it.
    resolver: Arc<dyn OutboxResolver>,
    /// Publish nothing but gift wraps: set on NAP-CVM's carrier, not on the
    /// others that share this type (NAP-WEBRTC's signaling is plaintext by
    /// design).
    wraps_only: bool,
}

impl PoolCvmRelays {
    pub(crate) fn new(
        content: Arc<crate::content::Content>,
        signer: Arc<dyn Signer>,
        resolver: Arc<dyn OutboxResolver>,
    ) -> Self {
        Self {
            content,
            signer,
            resolver,
            wraps_only: false,
        }
    }

    /// NAP-CVM's carrier: refuses to publish anything but a gift wrap.
    pub(crate) fn wraps_only(mut self) -> Self {
        self.wraps_only = true;
        self
    }

    /// Whether `event` may be published through this carrier.
    fn admits(&self, event: &Event) -> bool {
        !self.wraps_only || is_gift_wrap(event)
    }
}

/// Whether `event` is a CEP-4 gift wrap. NAP-CVM's runtime wraps everything
/// it sends; its carrier checks again ([`PoolCvmRelays::wraps_only`]), so a
/// plaintext ContextVM message — which a public relay would publish for good —
/// never leaves the device whatever the runtime does.
fn is_gift_wrap(event: &Event) -> bool {
    let kind = event.kind.as_u16();
    let ok = kind == myco_napplet_runtime::nap::cvm::KIND_GIFT_WRAP
        || kind == myco_napplet_runtime::nap::cvm::KIND_GIFT_WRAP_EPHEMERAL;
    if !ok {
        tracing::error!(kind, "cvm: refused to publish an unwrapped event");
    }
    ok
}

/// The relays among `relays` that may be dialled now.
async fn dialable(relays: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for url in relays {
        if crate::outbox::dials_public(url).await {
            out.push(url.clone());
        } else {
            tracing::debug!(url, "cvm: relay refused (private or unresolvable)");
        }
    }
    out
}

fn filters_json(filters: &[Filter]) -> Vec<serde_json::Value> {
    filters
        .iter()
        .filter_map(|f| serde_json::to_value(f).ok())
        .collect()
}

#[async_trait]
impl CvmRelays for PoolCvmRelays {
    fn available(&self) -> bool {
        !self.content.is_offline_only()
    }

    fn default_relays(&self) -> Vec<String> {
        DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect()
    }

    /// The ContextVM defaults, then the relays the user publishes to — a
    /// server announced where the user is finds them there. Planned from
    /// what the outbox holds now, never waiting on a lookup; logged out, the
    /// defaults alone.
    async fn discovery_relays(&self) -> Vec<String> {
        let mut out = self.default_relays();
        let Ok(me) = self.signer.public_key().await else {
            return out;
        };
        let plan = self.resolver.plan_stored(Direction::Read, &[me], &[]).await;
        for lane in plan.lanes {
            if out.len() >= MAX_DISCOVERY_RELAYS {
                break;
            }
            if let RelayLane::Internet { url } = lane {
                if !out.contains(&url) {
                    out.push(url);
                }
            }
        }
        out
    }

    async fn query(
        &self,
        relays: &[String],
        filters: Vec<Filter>,
        timeout: Duration,
    ) -> Vec<Event> {
        if !self.available() {
            return Vec::new();
        }
        let json = filters_json(&filters);
        let reads = dialable(relays).await.into_iter().map(|url| {
            let json = json.clone();
            async move {
                let mut got = Vec::new();
                let _ = tokio::time::timeout(
                    timeout,
                    crate::relay_pool::request(&url, json, |e| got.push(e)),
                )
                .await;
                got
            }
        });
        let mut seen = std::collections::HashSet::new();
        futures_util::future::join_all(reads)
            .await
            .into_iter()
            .flatten()
            .filter(|e| seen.insert(e.id))
            .collect()
    }

    async fn publish(&self, relays: &[String], event: &Event, timeout: Duration) -> bool {
        if !self.available() || !self.admits(event) {
            return false;
        }
        publish_on(dialable(relays).await, event, timeout).await
    }

    async fn listen(
        &self,
        relays: &[String],
        filters: Vec<Filter>,
        deliver: Arc<dyn Fn(Event) + Send + Sync>,
    ) -> CvmListen {
        if !self.available() {
            return CvmListen::none();
        }
        listen_on(
            dialable(relays).await,
            &filters,
            deliver,
            self.content.offline_only_changes(),
        )
        .await
    }
}

/// The listen itself, on relays already cleared for dialling: one task per
/// relay, each resubscribing after a drop until the listen is dropped, and
/// waiting for the internet to come back while `offline` says it is off.
/// Returns once one relay said EOSE, or after [`LISTEN_READY`].
async fn listen_on(
    urls: Vec<String>,
    filters: &[Filter],
    deliver: Arc<dyn Fn(Event) + Send + Sync>,
    offline: tokio::sync::watch::Receiver<bool>,
) -> CvmListen {
    let json = filters_json(filters);
    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(urls.len().max(1));
    // Own tasks before the readiness await: cancelling startup must abort
    // subscriptions too, not detach their JoinHandles.
    let mut tasks = AbortOnDrop(Vec::new());
    for url in urls {
        let json = json.clone();
        let deliver = deliver.clone();
        let ready = ready_tx.clone();
        let mut offline = offline.clone();
        tasks.0.push(tokio::spawn(async move {
            // Kept open until the listen is dropped (the task aborted),
            // reconnecting after a relay drops it.
            loop {
                let (tx, mut rx) = mpsc::channel::<Event>(256);
                let eose = AtomicBool::new(false);
                let deliver = deliver.clone();
                let forward = async {
                    while let Some(event) = rx.recv().await {
                        deliver(event);
                    }
                };
                let watch_ready = async {
                    // A relay answers EOSE once the subscription is live.
                    // Watched only while `listen` waits for it: a relay that
                    // never says EOSE costs no timer for the rest of the
                    // session.
                    let until = tokio::time::Instant::now() + LISTEN_READY;
                    while tokio::time::Instant::now() < until {
                        if eose.load(std::sync::atomic::Ordering::SeqCst) {
                            let _ = ready.try_send(());
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    std::future::pending::<()>().await
                };
                let sub = crate::relay_pool::subscribe(&url, json.clone(), tx, &eose);
                tokio::select! {
                    result = sub => {
                        if let Err(e) = result {
                            tracing::debug!(url, error = %e, "cvm: listen ended");
                        }
                    }
                    _ = forward => {}
                    _ = watch_ready => {}
                }
                if offline.wait_for(|off| !*off).await.is_err() {
                    return;
                }
                tokio::time::sleep(RELISTEN_AFTER).await;
            }
        }));
    }
    drop(ready_tx);
    // Live on one relay is enough to publish: the server answers on the
    // relays it was asked on, and the listen covers all of them.
    let live = tokio::time::timeout(LISTEN_READY, ready_rx.recv()).await;
    if !matches!(live, Ok(Some(()))) {
        tracing::debug!("cvm: no relay confirmed the listen; publishing anyway");
    }
    CvmListen::new(tasks)
}

/// The publish itself, on relays already cleared for dialling: one task per
/// relay, each bounded by `timeout`. Answers `true` as soon as one relay
/// accepts; the others carry on in the background, so the event still
/// reaches every relay that will take it. `false` once every relay refused
/// or timed out.
///
/// Waiting for all of them made every caller as slow as the slowest relay:
/// one that never answers cost each WebRTC signal the whole timeout, and a
/// session's hellos, offers and answers queue behind each other.
async fn publish_on(urls: Vec<String>, event: &Event, timeout: Duration) -> bool {
    let (tx, mut rx) = mpsc::channel::<bool>(urls.len().max(1));
    for url in urls {
        let tx = tx.clone();
        let event = event.clone();
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let result =
                tokio::time::timeout(timeout, crate::relay_pool::publish(&url, &event)).await;
            let accepted = matches!(result, Ok(Ok(true)));
            tracing::debug!(
                url,
                accepted,
                ms = started.elapsed().as_millis() as u64,
                outcome = ?result.as_ref().map(|r| r.as_ref().map_err(|e| e.to_string())),
                "cvm: relay publish"
            );
            let _ = tx.send(accepted).await;
        });
    }
    drop(tx);
    while let Some(accepted) = rx.recv().await {
        if accepted {
            return true;
        }
    }
    false
}

/// Stops the listen's tasks when the session that holds it goes.
struct AbortOnDrop(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use std::sync::Mutex;

    /// NAP-CVM's carrier takes only gift wraps; the same type carrying
    /// NAP-WEBRTC's plaintext signals (kind 25050) takes them too.
    #[test]
    fn only_the_cvm_carrier_is_held_to_gift_wraps() {
        let dir = std::env::temp_dir().join(format!(
            "myco-cvm-carrier-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let content = Arc::new(crate::content::Content::open(&dir).unwrap());
        let carrier = || {
            PoolCvmRelays::new(
                content.clone(),
                Arc::new(myco_napplet_runtime::testing::TestSigner::new()),
                Arc::new(myco_napplet_runtime::testing::OutboxFixture::new(
                    content.relay(),
                )),
            )
        };
        let keys = Keys::generate();
        let event = |kind: u16| {
            EventBuilder::new(Kind::Custom(kind), "{}")
                .sign_with_keys(&keys)
                .unwrap()
        };

        let cvm = carrier().wraps_only();
        assert!(!cvm.admits(&event(25910)), "plaintext ContextVM");
        assert!(!cvm.admits(&event(1)));
        assert!(cvm.admits(&event(1059)));
        assert!(cvm.admits(&event(21059)));

        let webrtc = carrier();
        assert!(webrtc.admits(&event(25050)), "a WebRTC signal");
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn relay() -> String {
        let store = Arc::new(myco_relay::RelayStore::in_memory());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(crate::mesh_relay::serve_on(store, listener));
        url
    }

    /// A real WebSocket peer that records requests but deliberately withholds EOSE.
    async fn recording_relay() -> (String, mpsc::UnboundedReceiver<serde_json::Value>) {
        use futures_util::StreamExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            while let Some(Ok(frame)) = ws.next().await {
                let Ok(text) = frame.to_text() else { continue };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                    continue;
                };
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        (url, rx)
    }

    async fn next_frame(rx: &mut mpsc::UnboundedReceiver<serde_json::Value>) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("no relay frame before deadline")
            .expect("relay closed")
    }

    #[tokio::test]
    async fn cancelling_listen_before_eose_closes_its_subscription() {
        let (url, mut frames) = recording_relay().await;
        let pending = tokio::spawn(async move {
            listen_on(
                vec![url],
                &[Filter::new().kind(Kind::TextNote)],
                Arc::new(|_| {}),
                tokio::sync::watch::channel(false).1,
            )
            .await
        });
        let req = next_frame(&mut frames).await;
        assert_eq!(req[0], "REQ");
        assert!(!pending.is_finished(), "listen returned without EOSE");
        pending.abort();
        assert!(matches!(pending.await, Err(e) if e.is_cancelled()));
        assert_eq!(
            next_frame(&mut frames).await,
            serde_json::json!(["CLOSE", req[1]])
        );
    }

    /// A relay that drops the first connection after its `REQ`, and records
    /// the `REQ`s of the ones after it.
    async fn dropping_relay() -> (String, mpsc::UnboundedReceiver<serde_json::Value>) {
        use futures_util::StreamExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut first = true;
            while let Ok((socket, _)) = listener.accept().await {
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                if std::mem::take(&mut first) {
                    ws.next().await;
                    continue;
                }
                let tx = tx.clone();
                tokio::spawn(async move {
                    while let Some(Ok(frame)) = ws.next().await {
                        if let Ok(value) = serde_json::from_str(frame.to_text().unwrap_or("")) {
                            let _ = tx.send(value);
                        }
                    }
                });
            }
        });
        (url, rx)
    }

    /// A relay dropping the listen while the internet is off doesn't end it:
    /// it listens again once the internet is back.
    #[tokio::test]
    async fn a_listen_dropped_while_offline_returns_with_the_internet() {
        let (url, mut frames) = dropping_relay().await;
        let (offline, offline_rx) = tokio::sync::watch::channel(true);
        let _listen = listen_on(
            vec![url],
            &[Filter::new().kind(Kind::TextNote)],
            Arc::new(|_| {}),
            offline_rx,
        )
        .await;
        offline.send_replace(false);
        let req = tokio::time::timeout(RELISTEN_AFTER * 2, frames.recv())
            .await
            .expect("never listened again")
            .unwrap();
        assert_eq!(req[0], "REQ");
    }

    fn addressed(to: &Keys, n: u32) -> Event {
        EventBuilder::new(Kind::TextNote, format!("{n}"))
            .tags([Tag::public_key(to.public_key())])
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    async fn heard(got: &Mutex<Vec<Event>>, n: usize) -> bool {
        for _ in 0..100 {
            if got.lock().unwrap().len() >= n {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// Accepts a connection and never says anything: a relay that hangs.
    async fn silent_relay() -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let held = tokio::spawn(async move {
            let mut sockets = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                sockets.push(socket);
            }
        });
        (url, held)
    }

    /// One relay that never answers does not hold the publish back: it
    /// returns once another relay accepted, well inside the timeout.
    #[tokio::test]
    async fn a_publish_returns_on_the_first_relay_that_accepts() {
        let good = relay().await;
        let (hang, _held) = silent_relay().await;
        let started = std::time::Instant::now();
        let ok = publish_on(
            vec![hang, good],
            &addressed(&Keys::generate(), 1),
            Duration::from_secs(10),
        )
        .await;
        assert!(ok);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "waited {:?} for the silent relay",
            started.elapsed()
        );
    }

    /// With no relay accepting, the publish says so once each has timed out.
    #[tokio::test]
    async fn a_publish_no_relay_takes_is_refused_after_the_timeout() {
        let (hang, _held) = silent_relay().await;
        let started = std::time::Instant::now();
        let ok = publish_on(
            vec![hang],
            &addressed(&Keys::generate(), 2),
            Duration::from_millis(300),
        )
        .await;
        assert!(!ok);
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(
            !publish_on(
                Vec::new(),
                &addressed(&Keys::generate(), 3),
                Duration::from_secs(1)
            )
            .await
        );
    }

    /// The listen is live when it returns: an event published right after
    /// reaches it. Dropping it stops delivery.
    #[tokio::test]
    async fn a_listen_is_live_when_it_returns_and_ends_when_dropped() {
        let url = relay().await;
        let me = Keys::generate();
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        let started = std::time::Instant::now();
        let listen = listen_on(
            vec![url.clone()],
            &[Filter::new().pubkey(me.public_key())],
            Arc::new(move |e| sink.lock().unwrap().push(e)),
            tokio::sync::watch::channel(false).1,
        )
        .await;
        assert!(
            started.elapsed() < LISTEN_READY,
            "returned on EOSE, not on the wait running out"
        );

        let first = addressed(&me, 1);
        assert!(crate::relay_pool::publish(&url, &first).await.unwrap());
        assert!(heard(&got, 1).await, "published after the listen, missed");
        assert_eq!(got.lock().unwrap()[0].id, first.id);

        drop(listen);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(crate::relay_pool::publish(&url, &addressed(&me, 2))
            .await
            .unwrap());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(got.lock().unwrap().len(), 1, "heard after the drop");
    }
}
