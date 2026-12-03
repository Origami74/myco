//! The link service: the neighborhood protocol over HTTP, under `/nh` on the
//! auth plane (`:4873`).
//!
//! ```text
//! POST /nh/{pk}/setup          SetupRequest -> SetupResponse      (the one-time secret)
//! GET  /nh/{pk}/offer          -> our offer for this link         (NIP-98, link key)
//! POST /nh/{pk}/neighborhoods  {add, remove} -> {n, pending}      (NIP-98, link key)
//! POST /nh/{pk}/end            -> 204                             (NIP-98, link key)
//! POST /nh/nearby              NearbyRequest -> NearbyResponse    (NIP-98; direct peers only)
//! ```
//!
//! `/nh/nearby` sets up an ephemeral link with no secret, for a device
//! directly in reach; see [`super::nearby`].
//!
//! `{pk}` is this side's link public key for the link (or invitation) in
//! question, so each link has its own URL and the URL a proof or signature
//! names is exactly one of ours. A device can be reached by several bases
//! (its FIPS address; later a Tor or public one): a request is checked
//! against each.
//!
//! Every refusal says only "refused": a stranger learns nothing about which
//! check failed.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::{Deserialize, Serialize};

use super::id::NeighborhoodId;
use super::link::{
    check_http_auth_by, http_auth, Link, LinkOffer, Links, OfferContent, Service, SetupRequest,
    SetupResponse, Shared,
};

/// What the routes need.
#[derive(Clone)]
pub struct LinkService {
    pub links: Arc<Links>,
    /// The device's neighborhoods, once the napplet host has built them.
    /// Until then the link relay answers 503.
    pub neighbors: Arc<std::sync::OnceLock<Arc<super::Neighbors>>>,
    /// This device's bases, e.g. `http://<npub>.fips:4873`. The first is the
    /// one invitations name first.
    pub bases: Vec<String>,
    /// Nearby: who is in reach, and the name nearby offers carry.
    pub nearby: Arc<super::nearby::Nearby>,
    /// Blobs being read and sent to links, held to a budget.
    pub blob_sends: Arc<BlobSends>,
}

impl LinkService {
    /// The link URL for one of our link keys, under each base.
    fn link_urls(&self, pk: &str) -> Vec<String> {
        self.bases.iter().map(|b| format!("{b}/nh/{pk}")).collect()
    }

    /// What we offer on a link. Every link gets our endpoints; what a peer may
    /// actually do is decided per request by the gates.
    pub fn offer(&self, pk: &str) -> OfferContent {
        let mut services: Vec<Service> = self
            .link_urls(pk)
            .into_iter()
            .map(|url| Service {
                kind: "link".into(),
                url,
                read: false,
                write: false,
                own: false,
            })
            .collect();
        // The link relay: this link's own door, scoped by `?n=`.
        services.extend(self.bases.iter().map(|b| Service {
            kind: "relay".into(),
            url: format!("{}/nh/{pk}/relay", b.replacen("http", "ws", 1)),
            read: true,
            write: true,
            own: false,
        }));
        OfferContent { services }
    }

    /// Start a link carrying `neighborhoods`, for a QR or link.
    #[cfg(test)]
    pub fn invite(&self, neighborhoods: Vec<Shared>, ttl_secs: u64) -> LinkOffer {
        self.invite_from(neighborhoods, ttl_secs, None)
    }

    /// As [`LinkService::invite`], saying who it is from.
    pub fn invite_from(
        &self,
        neighborhoods: Vec<Shared>,
        ttl_secs: u64,
        from: Option<String>,
    ) -> LinkOffer {
        // The URLs depend on the new key, so invite with none and fill them in.
        let mut offer = self
            .links
            .invite_from(Vec::new(), neighborhoods, ttl_secs, from);
        offer.link = self.link_urls(&offer.pk);
        offer
    }

    /// The link a NIP-98 header proves, for one of our link keys and a
    /// request at `/nh/{pk}/{rest}` with `body`.
    fn authorized(
        &self,
        headers: &HeaderMap,
        method: &str,
        pk: &str,
        rest: &str,
        body: &[u8],
    ) -> Option<Link> {
        let header = headers.get("authorization")?.to_str().ok()?;
        let signer = self.link_urls(pk).iter().find_map(|url| {
            check_http_auth_by(header, method, &format!("{url}/{rest}"), body, |signer| {
                self.links.by_keys(signer, pk).is_some()
            })
        })?;
        let link = self.links.by_keys(&signer, pk)?;
        self.links.mark_seen(&link.id);
        Some(link)
    }
}

pub fn routes(service: LinkService) -> Router {
    Router::new()
        .route("/nh/nearby", post(nearby))
        .route("/nh/{pk}/setup", post(setup))
        .route("/nh/{pk}/offer", get(offer))
        .route("/nh/{pk}/neighborhoods", post(neighborhoods))
        .route("/nh/{pk}/end", post(end))
        .route("/nh/{pk}/relay", get(relay))
        .route("/nh/{pk}/blob/{sha256}", get(blob).head(blob_head))
        .with_state(service)
}

fn refused() -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({ "error": "refused" })),
    )
        .into_response()
}

/// Marks a listener whose connections' source addresses are not vouched for
/// by FIPS (a kernel socket beside the mesh stack). See
/// `auth_service::serve`.
#[derive(Debug, Clone, Copy)]
pub struct SourceUntrusted;

/// `POST /nh/nearby`: an ephemeral link with a device directly in reach.
/// The source address is the check, so it is read from the connection
/// (present when served with connect info, as the auth plane is), and only
/// where FIPS vouches for it.
async fn nearby(State(svc): State<LinkService>, request: axum::extract::Request) -> Response {
    let source = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip())
        .filter(|_| request.extensions().get::<SourceUntrusted>().is_none());
    let auth = request
        .headers()
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .map(str::to_string);
    let Ok(body) = axum::body::to_bytes(request.into_body(), 1 << 16).await else {
        return refused();
    };
    match super::nearby::answer(
        &svc,
        source,
        auth.as_deref(),
        &body,
        std::time::Instant::now(),
    ) {
        Ok(response) => axum::Json(response).into_response(),
        Err(super::nearby::Refusal::Used(proof)) => (
            axum::http::StatusCode::CONFLICT,
            axum::Json(super::nearby::UsedSecret {
                error: "used".into(),
                proof,
            }),
        )
            .into_response(),
        Err(super::nearby::Refusal::Refused) => refused(),
        Err(super::nearby::Refusal::Busy) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({ "error": "busy" })),
        )
            .into_response(),
    }
}

async fn setup(State(svc): State<LinkService>, Path(pk): Path<String>, body: Bytes) -> Response {
    let Ok(request) = serde_json::from_slice::<SetupRequest>(&body) else {
        return refused();
    };
    let ours = svc.offer(&pk);
    // The proof names the URL the joiner used: one of ours.
    for url in svc.link_urls(&pk) {
        match svc.links.accept(&pk, &url, &request, &ours, None) {
            Ok((link, response)) => {
                tracing::info!(link = %link.id, n = link.neighborhoods.len(), "link set up");
                return axum::Json(response).into_response();
            }
            Err(super::link::Refused::BadProof) => continue,
            Err(why) => {
                tracing::info!(?why, "link setup refused");
                return refused();
            }
        }
    }
    refused()
}

async fn offer(
    State(svc): State<LinkService>,
    Path(pk): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(link) = svc.authorized(&headers, "GET", &pk, "offer", &[]) else {
        return refused();
    };
    // No name in any offer: a nearby peer gets none at all, other links got
    // it in the invitation.
    axum::Json(svc.links.signed_offer(&link, &svc.offer(&pk))).into_response()
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Change {
    #[serde(default)]
    pub add: Vec<Shared>,
    #[serde(default)]
    pub remove: Vec<NeighborhoodId>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Changed {
    /// What the link carries now.
    pub n: Vec<NeighborhoodId>,
    /// Additions waiting for this side's user.
    pub pending: Vec<NeighborhoodId>,
}

/// Removals take effect at once. Additions need this side's user — a
/// neighborhood with a random id must never be added unasked — so they are
/// held as pending until the shell can ask.
async fn neighborhoods(
    State(svc): State<LinkService>,
    Path(pk): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(link) = svc.authorized(&headers, "POST", &pk, "neighborhoods", &body) else {
        return refused();
    };
    let Ok(change) = serde_json::from_slice::<Change>(&body) else {
        return refused();
    };
    // An ephemeral link carries auto-accepted neighborhoods only, and those
    // need no one's yes: what both carry is added at once, the rest ignored.
    if link.ephemeral.is_some() {
        let ours: Vec<NeighborhoodId> = svc
            .neighbors
            .get()
            .map(|n| n.auto_accepted().into_iter().map(|s| s.id).collect())
            .unwrap_or_default();
        let add: Vec<NeighborhoodId> = change
            .add
            .iter()
            .map(|s| s.id)
            .filter(|id| ours.contains(id))
            .collect();
        let now = svc
            .links
            .set_neighborhoods(&link.id, &add, &change.remove)
            .unwrap_or_default();
        if now.is_empty() {
            svc.links.end(&link.id);
        }
        return axum::Json(Changed {
            n: now.into_iter().collect(),
            pending: Vec::new(),
        })
        .into_response();
    }
    let now = svc
        .links
        .set_neighborhoods(&link.id, &[], &change.remove)
        .unwrap_or_default();
    let pending = svc.links.hold_pending(&link.id, change.add);
    // They took away the last thing we shared: the connection is over.
    if now.is_empty() && pending.is_empty() {
        svc.links.end(&link.id);
        tracing::info!(link = %link.id, "link ended: nothing left to share");
    }
    axum::Json(Changed {
        n: now.into_iter().collect(),
        pending,
    })
    .into_response()
}

async fn end(
    State(svc): State<LinkService>,
    Path(pk): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(link) = svc.authorized(&headers, "POST", &pk, "end", &body) else {
        return refused();
    };
    svc.links.end(&link.id);
    tracing::info!(link = %link.id, "link ended by the peer");
    StatusCode::NO_CONTENT.into_response()
}

// --- the link relay -----------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Scope {
    n: String,
    #[serde(default)]
    ttl: u8,
}

/// `GET /nh/{pk}/relay?n=…&ttl=…`: a NIP-01 WebSocket scoped to one
/// neighborhood the link carries. Signed (NIP-98) over the URL in http form.
async fn relay(
    State(svc): State<LinkService>,
    Path(pk): Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    axum::extract::Query(scope): axum::extract::Query<Scope>,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    let rest = format!("relay?{}", query.unwrap_or_default());
    let Some(link) = svc.authorized(&headers, "GET", &pk, &rest, &[]) else {
        return refused();
    };
    let Some(slot) = svc.links.relay_slot(&link.id) else {
        return (StatusCode::TOO_MANY_REQUESTS, "too many sockets").into_response();
    };
    let ws = ws
        .max_message_size(MAX_RELAY_MESSAGE)
        .max_frame_size(MAX_RELAY_MESSAGE);
    let Some(n) = NeighborhoodId::from_hex(&scope.n) else {
        return refused();
    };
    let Some(neighbors) = svc.neighbors.get().cloned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !link.neighborhoods.contains(&n) || !neighbors.carries(n) {
        return refused();
    }
    let guard = SocketGuard::new(svc.links.clone(), slot);
    ws.on_upgrade(move |socket| relay_session(socket, neighbors, link, n, scope.ttl, guard))
}

async fn relay_session(
    mut socket: axum::extract::ws::WebSocket,
    neighbors: Arc<super::Neighbors>,
    link: Link,
    n: NeighborhoodId,
    ttl: u8,
    mut guard: SocketGuard,
) {
    use axum::extract::ws::Message;
    use tokio::sync::broadcast::error::RecvError;
    // Open subscriptions: new events in `n` matching one follow it.
    let mut open: BTreeMap<String, Vec<nostr::Filter>> = BTreeMap::new();
    // The live feed, held only while a subscription is open: one held and
    // not read would pin the feed's events, and fall behind it so the next
    // `REQ` closed at once.
    let mut live: Option<super::data::ScopedLive> = None;
    loop {
        if open.is_empty() {
            live = None;
        }
        let idle_at = guard.idle_at();
        let replies: Vec<String> = tokio::select! {
            // The link ended or stopped carrying `n`: so does this socket.
            still = guard.changed(&link.id, n) => {
                if !still {
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
                continue;
            }
            _ = tokio::time::sleep_until(idle_at), if open.is_empty() => {
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
            frame = socket.recv() => {
                let Some(Ok(frame)) = frame else { return };
                if !guard.on_frame(&link.id, n) {
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
                let Message::Text(text) = frame else {
                    continue;
                };
                let Ok(serde_json::Value::Array(msg)) =
                    serde_json::from_str::<serde_json::Value>(&text)
                else {
                    continue;
                };
                match msg.first().and_then(|v| v.as_str()) {
                    Some("EVENT") => {
                        let Some(event) = msg
                            .get(1)
                            .and_then(|v| nostr::Event::deserialize(v).ok())
                        else {
                            continue;
                        };
                        let id = event.id.to_hex();
                        // Only where this side offers relay writes.
                        if !neighbors.offer(n).is_some_and(|o| o.relay_write) {
                            vec![serde_json::json!([
                                "OK", id, false, "restricted: no relay writes here"
                            ]).to_string()]
                        } else {
                            let took = neighbors.receive(n, event, &link.id, ttl).await;
                            vec![serde_json::json!(["OK", id, took, ""]).to_string()]
                        }
                    }
                    Some("REQ") if !neighbors.offer(n).is_some_and(|o| o.relay_read) => {
                        // Only where this side offers relay reads.
                        let sub = msg.get(1).cloned().unwrap_or_default();
                        if let Some(sub) = sub.as_str() {
                            open.remove(sub);
                        }
                        vec![serde_json::json!([
                            "CLOSED", sub, "restricted: no relay reads here"
                        ]).to_string()]
                    }
                    Some("REQ")
                        if msg.get(1).and_then(|v| v.as_str()).is_some_and(|sub| {
                            open.len() >= MAX_OPEN_REQS && !open.contains_key(sub)
                        }) =>
                    {
                        // Refused out loud: a follower told `CLOSED` tries
                        // again, one answered and silently dropped would wait
                        // for events that never come.
                        let sub = msg.get(1).cloned().unwrap_or_default();
                        vec![serde_json::json!([
                            "CLOSED", sub, "error: too many subscriptions on this socket"
                        ]).to_string()]
                    }
                    Some("REQ") => {
                        // Before the backlog is read, so nothing kept
                        // meanwhile is missed.
                        if live.is_none() {
                            live = Some(neighbors.live_events_in(n));
                        }
                        let sub = msg.get(1).cloned().unwrap_or_default();
                        let filters: Vec<nostr::Filter> = msg
                            .iter()
                            .skip(2)
                            .filter_map(|v| nostr::Filter::deserialize(v).ok())
                            .collect();
                        let mut out: Vec<String> = neighbors
                            .link_backlog(n, &filters)
                            .await
                            .into_iter()
                            .map(|e| super::frames::delivery(&sub, &e))
                            .collect();
                        out.push(serde_json::json!(["EOSE", sub]).to_string());
                        if let Some(sub) = sub.as_str() {
                            open.insert(sub.to_string(), filters);
                        }
                        out
                    }
                    Some("CLOSE") => {
                        if let Some(sub) = msg.get(1).and_then(|v| v.as_str()) {
                            open.remove(sub);
                        }
                        Vec::new()
                    }
                    _ => Vec::new(),
                }
            }
            kept = next_kept(&mut live), if !open.is_empty() => match kept {
                // Only what may be passed on: a push like a forward, which
                // the peer keeps as pulled. And only while reads are offered.
                Ok(kept)
                    if neighbors.link_may_see(&link.id, n, &kept)
                        && neighbors.offer(n).is_some_and(|o| o.relay_read) =>
                {
                    let any = nostr::filter::MatchEventOptions::new();
                    open.iter()
                        .filter(|(_, fs)| fs.iter().any(|f| f.match_event(&kept.event, any)))
                        .map(|(sub, _)| super::frames::delivery(sub, &kept.event))
                        .collect()
                }
                Ok(_) => continue,
                // This socket fell behind the neighborhood's live feed and
                // missed events. Not silently: every open `REQ` is closed, so
                // its follower subscribes again and gets what is kept from
                // the backlog. Signals missed meanwhile are gone.
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(link = %link.id, missed, "link relay socket fell behind; closing its subscriptions");
                    std::mem::take(&mut open)
                        .into_keys()
                        .map(|sub| serde_json::json!(["CLOSED", sub, "error: fell behind; subscribe again"]).to_string())
                        .collect()
                }
                Err(RecvError::Closed) => return,
            },
        };
        for reply in replies {
            if socket.send(Message::text(reply)).await.is_err() {
                return;
            }
        }
    }
}

/// The next on the live feed, or never without one.
async fn next_kept(
    live: &mut Option<super::data::ScopedLive>,
) -> Result<super::data::Kept, tokio::sync::broadcast::error::RecvError> {
    match live {
        Some(live) => live.recv().await,
        None => std::future::pending().await,
    }
}

/// Most subscriptions one link relay connection keeps open.
const MAX_OPEN_REQS: usize = 16;

/// The largest message or frame a link relay socket reads.
pub const MAX_RELAY_MESSAGE: usize = 64 * 1024;
/// How long a link relay socket with no open subscription may sit with
/// nothing from the peer before it is closed.
pub const RELAY_IDLE: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// Sustained frames per second a peer may send on one relay socket, and the
/// burst it may spend at once. Past it the socket is closed.
pub(super) const FRAMES_PER_SEC: f64 = 20.0;
pub(super) const FRAME_BURST: f64 = 100.0;

/// What keeps one link relay socket honest: it holds one of its link's
/// sockets ([`super::link::RelaySlot`]), lives only while the link carries
/// its neighborhood, closes when idle, and paces the peer's frames.
pub(crate) struct SocketGuard {
    links: Arc<Links>,
    changes: tokio::sync::watch::Receiver<u64>,
    _slot: super::link::RelaySlot,
    last_frame: tokio::time::Instant,
    tokens: f64,
    refilled: tokio::time::Instant,
}

impl SocketGuard {
    fn new(links: Arc<Links>, slot: super::link::RelaySlot) -> Self {
        let now = tokio::time::Instant::now();
        Self {
            changes: links.watch(),
            links,
            _slot: slot,
            last_frame: now,
            tokens: FRAME_BURST,
            refilled: now,
        }
    }

    /// Waits for the links to change, then whether `link_id` still carries
    /// `n`. `false` too when the links are gone.
    async fn changed(&mut self, link_id: &str, n: NeighborhoodId) -> bool {
        if self.changes.changed().await.is_err() {
            return false;
        }
        self.links.carries(link_id, n)
    }

    /// When this socket counts as idle.
    fn idle_at(&self) -> tokio::time::Instant {
        self.last_frame + RELAY_IDLE
    }

    /// A frame came from the peer: whether to go on reading. Not when the
    /// link no longer carries `n`, nor when the peer is over its pace.
    fn on_frame(&mut self, link_id: &str, n: NeighborhoodId) -> bool {
        let now = tokio::time::Instant::now();
        self.last_frame = now;
        let elapsed = now.saturating_duration_since(self.refilled).as_secs_f64();
        self.tokens = (self.tokens + elapsed * FRAMES_PER_SEC).min(FRAME_BURST);
        self.refilled = now;
        if self.tokens < 1.0 {
            tracing::debug!(link = %link_id, "link relay socket over its pace; closed");
            return false;
        }
        self.tokens -= 1.0;
        self.links.carries(link_id, n)
    }
}

// --- link blobs -----------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct BlobScope {
    n: String,
}

/// `GET /nh/{pk}/blob/{sha256}?n=…`: a blob kept here in a neighborhood the
/// link carries, if this side offers blob reads there. Nothing outside that
/// neighborhood's scope is served. Signed (NIP-98) over the full URL.
async fn blob(
    State(svc): State<LinkService>,
    Path((pk, sha256)): Path<(String, String)>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    axum::extract::Query(scope): axum::extract::Query<BlobScope>,
    headers: HeaderMap,
) -> Response {
    let rest = format!("blob/{sha256}?{}", query.unwrap_or_default());
    let Some(link) = svc.authorized(&headers, "GET", &pk, &rest, &[]) else {
        return refused();
    };
    let Some(n) = NeighborhoodId::from_hex(&scope.n) else {
        return refused();
    };
    let Some(neighbors) = svc.neighbors.get().cloned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !link.neighborhoods.contains(&n) {
        return refused();
    }
    // A blob is read whole into memory: only a few reads at once, so 64
    // requests in flight can't hold 64 large files while they read.
    let Ok(reading) = svc.blob_sends.reading.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Some(bytes) = neighbors.link_blob(n, &sha256).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Then it is held until sent: its bytes count against the budget.
    let Some(sending) = svc.blob_sends.start(&link.id, bytes.len()) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    drop(reading);
    let len = HeaderValue::from(bytes.len());
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            ),
            (header::CONTENT_LENGTH, len),
        ],
        Body::from_stream(send_blob(bytes, sending)),
    )
        .into_response()
}

/// A blob's body, in chunks, fed by a task that holds the blob and its
/// share of the budget. A peer that stops reading for [`BLOB_SEND_IDLE`]
/// is cut off: the task ends, the body ends short of its length, and the
/// budget is freed.
fn send_blob(
    bytes: Vec<u8>,
    sending: BlobSending,
) -> impl futures_util::Stream<Item = Result<Bytes, Infallible>> + Send {
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
    tokio::spawn(async move {
        let _sending = sending;
        for chunk in bytes.chunks(BLOB_SEND_CHUNK) {
            // Copied: a slice of one buffer would keep all of it alive for
            // as long as the connection holds the chunk.
            let sent =
                tokio::time::timeout(BLOB_SEND_IDLE, tx.send(Bytes::copy_from_slice(chunk))).await;
            if !matches!(sent, Ok(Ok(()))) {
                tracing::debug!("link blob send stalled or dropped; cut off");
                return;
            }
        }
    });
    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (Ok(chunk), rx))
    })
}

/// `HEAD /nh/{pk}/blob/{sha256}?n=…`: whether [`blob`] would serve it, with
/// no body. Signed (NIP-98, method `HEAD`) over the full URL.
async fn blob_head(
    State(svc): State<LinkService>,
    Path((pk, sha256)): Path<(String, String)>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    axum::extract::Query(scope): axum::extract::Query<BlobScope>,
    headers: HeaderMap,
) -> Response {
    let rest = format!("blob/{sha256}?{}", query.unwrap_or_default());
    let Some(link) = svc.authorized(&headers, "HEAD", &pk, &rest, &[]) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Some(n) = NeighborhoodId::from_hex(&scope.n) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Some(neighbors) = svc.neighbors.get().cloned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !link.neighborhoods.contains(&n) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if neighbors.link_has(n, &sha256).await {
        StatusCode::OK.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

// --- presence -------------------------------------------------------------------

/// How often each link is checked on.
pub const PRESENCE_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

const PRESENCE_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(60);
const PRESENCE_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(600);

struct PresenceRetry {
    urls: Vec<String>,
    next: tokio::time::Instant,
    delay: std::time::Duration,
    checking: bool,
}

impl PresenceRetry {
    fn new(urls: Vec<String>, now: tokio::time::Instant) -> Self {
        Self {
            urls,
            next: now,
            delay: PRESENCE_RETRY_FIRST,
            checking: false,
        }
    }

    fn start(&mut self, urls: Vec<String>, now: tokio::time::Instant) -> bool {
        if self.urls != urls {
            self.urls = urls;
            self.next = now;
            self.delay = PRESENCE_RETRY_FIRST;
        }
        if self.checking || now < self.next {
            return false;
        }
        self.checking = true;
        true
    }

    /// The user is looking: drop any backoff so the next sweep checks now.
    fn wake(&mut self, now: tokio::time::Instant) {
        self.next = now;
        self.delay = PRESENCE_RETRY_FIRST;
    }

    fn finish(&mut self, now: tokio::time::Instant, success: bool) {
        self.checking = false;
        // The outer sweep supplies the successful cadence. Adding another
        // 30s after completion would skip its next tick for any nonzero RTT.
        self.next = if success { now } else { now + self.delay };
        self.delay = if success {
            PRESENCE_RETRY_FIRST
        } else {
            (self.delay * 2).min(PRESENCE_RETRY_MAX)
        };
    }
}

fn presence_urls(link: &Link) -> Vec<String> {
    link.services()
        .into_iter()
        .filter(|s| s.kind == "link")
        .map(|s| s.url)
        .collect()
}

/// Keep links' presence current, without letting an unavailable peer pile up
/// checks. Failed checks back off from 60s to 10min; success returns to 30s.
/// New endpoints bypass old backoff, but never overlap a check for that link.
/// Retry state is transient and only kept for links still sharing something.
/// `wake` (Myco coming on screen) clears every backoff and checks at once, so
/// a peer that came back is seen when the user looks, not up to 10min later.
pub async fn keep_in_touch(links: Arc<Links>, wake: Arc<tokio::sync::Notify>) {
    let mut tick = tokio::time::interval(PRESENCE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let retries: Arc<Mutex<BTreeMap<String, PresenceRetry>>> = Arc::default();
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = wake.notified() => {
                let now = tokio::time::Instant::now();
                for retry in retries.lock().unwrap().values_mut() {
                    retry.wake(now);
                }
                tick.reset();
            }
        }
        let active: Vec<_> = links
            .all()
            .into_iter()
            .filter(|l| !l.neighborhoods.is_empty())
            .collect();
        let ids: BTreeSet<_> = active.iter().map(|l| l.id.as_str()).collect();
        retries
            .lock()
            .unwrap()
            .retain(|id, retry| retry.checking || ids.contains(id.as_str()));
        for link in active {
            let urls = presence_urls(&link);
            let now = tokio::time::Instant::now();
            if !retries
                .lock()
                .unwrap()
                .entry(link.id.clone())
                .or_insert_with(|| PresenceRetry::new(urls.clone(), now))
                .start(urls.clone(), now)
            {
                continue;
            }
            let links = links.clone();
            let retries = retries.clone();
            tokio::spawn(async move {
                let success = check_presence(&links, &link).await;
                let current = links
                    .by_keys(&link.peer, &link.own_pk())
                    .filter(|l| !l.neighborhoods.is_empty());
                let mut retries = retries.lock().unwrap();
                if let Some(current) = current {
                    if let Some(retry) = retries.get_mut(&link.id) {
                        let now = tokio::time::Instant::now();
                        let current_urls = presence_urls(&current);
                        if current_urls == urls {
                            retry.finish(now, success);
                        } else {
                            *retry = PresenceRetry::new(current_urls, now);
                        }
                    }
                } else {
                    retries.remove(&link.id);
                }
            });
        }
    }
}

/// One bounded presence exchange. Header reachability survives a body timeout,
/// but only while the offer generation used to dial is still current.
async fn check_presence(links: &Links, link: &Link) -> bool {
    let mut headers_seen = false;
    let result = tokio::time::timeout(CALL_TIMEOUT, async {
        let Ok(resp) = call(link, reqwest::Method::GET, "offer", None).await else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        // Both writes must reject an offer replaced during the call.
        if !links.record_presence(link, None) {
            return false;
        }
        headers_seen = true;
        let offer = read_capped(resp, MAX_ANSWER)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice::<nostr::Event>(&bytes).ok());
        links.record_presence(link, offer)
    })
    .await;
    result.unwrap_or_else(|_| {
        // A stalled offer body is not transport unavailability. Do not mark
        // seen again here: the observation happened when headers arrived.
        headers_seen
            && links
                .by_keys(&link.peer, &link.own_pk())
                .is_some_and(|current| {
                    current.id == link.id
                        && !current.neighborhoods.is_empty()
                        && current.peer_offer.as_ref().map(|e| e.id)
                            == link.peer_offer.as_ref().map(|e| e.id)
                })
    })
}

/// Blobs read for links at once; past it, 503 and the peer tries later.
const MAX_BLOBS_READING: usize = 4;

/// Bytes of blobs held for links while they're sent, in all.
const BLOB_SEND_BUDGET: usize = 128 << 20;

/// One link's share of [`BLOB_SEND_BUDGET`]: room for the largest blob, so
/// one peer pulling large files can't hold all of it.
const BLOB_SEND_PER_LINK: usize = super::data::MAX_LINK_BLOB as usize;

/// A blob is sent in chunks of this size.
const BLOB_SEND_CHUNK: usize = 64 << 10;

/// How long a peer may take to read one chunk before it is cut off: the
/// same idle limit a fetching phone gives up after.
#[cfg(not(test))]
const BLOB_SEND_IDLE: std::time::Duration = crate::http::TRANSFER_IDLE;
#[cfg(test)]
pub(super) const BLOB_SEND_IDLE: std::time::Duration = std::time::Duration::from_secs(3);

/// Blobs being read and sent to links: a few reads at once, then the bytes
/// held while sending, in all and per link.
pub struct BlobSends {
    reading: Arc<tokio::sync::Semaphore>,
    held: Arc<Mutex<BlobsHeld>>,
}

#[derive(Default)]
struct BlobsHeld {
    total: usize,
    by_link: BTreeMap<String, usize>,
}

impl Default for BlobSends {
    fn default() -> Self {
        Self {
            reading: Arc::new(tokio::sync::Semaphore::new(MAX_BLOBS_READING)),
            held: Arc::default(),
        }
    }
}

impl BlobSends {
    /// Holds `len` bytes for `link` while they're sent, or `None` if that
    /// is past the budget in all or the link's share.
    fn start(&self, link: &str, len: usize) -> Option<BlobSending> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let link_held = held.by_link.get(link).copied().unwrap_or(0);
        if held.total + len > BLOB_SEND_BUDGET || link_held + len > BLOB_SEND_PER_LINK {
            return None;
        }
        held.total += len;
        held.by_link.insert(link.to_owned(), link_held + len);
        Some(BlobSending {
            held: self.held.clone(),
            link: link.to_owned(),
            len,
        })
    }
}

/// Bytes held for one blob being sent; given back on drop.
struct BlobSending {
    held: Arc<Mutex<BlobsHeld>>,
    link: String,
    len: usize,
}

impl Drop for BlobSending {
    fn drop(&mut self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held.total -= self.len;
        if let Some(n) = held.by_link.get_mut(&self.link) {
            *n -= self.len;
            if *n == 0 {
                held.by_link.remove(&self.link);
            }
        }
    }
}

/// The most of a peer's link URLs a call tries. An offer is the peer's
/// to write: a thousand blackholed URLs must not cost a thousand dials.
pub const MAX_LINK_URLS: usize = 4;

/// How long one call to a peer may take in all, over every URL it tries.
pub const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// The largest answer read from a peer's link service: an offer or a setup
/// answer is a few signed events.
pub const MAX_ANSWER: usize = 64 * 1024;

/// A response's body, refused once it passes `limit` bytes: read as it
/// streams, so a peer cannot make us hold more.
pub(super) async fn read_capped(
    mut resp: reqwest::Response,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    if resp.content_length().is_some_and(|n| n > limit as u64) {
        anyhow::bail!("answer larger than {limit} bytes");
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > limit {
            anyhow::bail!("answer larger than {limit} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

// --- the joining side ----------------------------------------------------------

/// The client a URL is reached with: the mesh for `.fips` and mesh
/// addresses, the internet otherwise. Either refuses what its reach does not
/// cover (see [`crate::http`]).
pub(super) fn client_for(url: &str) -> crate::http::HttpClient {
    client_of(url, false)
}

/// The client for `url`, mesh or internet; `transfer` for one without a
/// total timeout ([`crate::http::TRANSFER_IDLE`] only), for blobs.
fn client_of(url: &str, transfer: bool) -> crate::http::HttpClient {
    let parsed = reqwest::Url::parse(url).ok();
    let mesh = match parsed.as_ref().and_then(|u| u.host()) {
        Some(nostr::types::url::Host::Domain(d)) => d.trim_end_matches('.').ends_with(".fips"),
        Some(nostr::types::url::Host::Ipv6(v6)) => {
            crate::http::is_mesh_address(std::net::IpAddr::V6(v6))
        }
        _ => false,
    };
    match (mesh, transfer) {
        (true, false) => crate::http::shared_mesh(),
        (true, true) => crate::http::shared_mesh_transfer(),
        (false, false) => crate::http::shared_internet(),
        (false, true) => crate::http::shared_internet_transfer(),
    }
}

/// Whether a link URL a peer handed us may be dialled at all: a mesh peer or
/// a public host (see [`crate::http::may_dial_peer`]).
fn dialable(url: &str) -> bool {
    reqwest::Url::parse(url)
        .map_err(|e| e.to_string())
        .and_then(|u| crate::http::may_dial_peer(&u))
        .is_ok()
}

/// Join a link from a scanned [`LinkOffer`], accepting `accept` of its
/// neighborhoods: try each of the initiator's URLs until one answers.
pub async fn join(
    links: &Links,
    offer: &LinkOffer,
    accept: Vec<NeighborhoodId>,
    ours: &(dyn Fn(&str) -> OfferContent + Sync),
    our_name: Option<&str>,
) -> anyhow::Result<Link> {
    let mut last = anyhow::anyhow!("the invitation names no link URL");
    for url in &offer.link {
        let Some((request, joining)) = Links::join(offer, url, accept.clone(), ours, our_name)
        else {
            anyhow::bail!("the invitation has expired");
        };
        if !dialable(url) {
            last = anyhow::anyhow!("{url}: not dialled");
            continue;
        }
        let sent = match client_for(url).post(&format!("{url}/setup")) {
            Ok(req) => {
                req.header("content-type", "application/json")
                    .body(serde_json::to_vec(&request)?)
                    .send()
                    .await
            }
            Err(e) => {
                last = anyhow::anyhow!("{url}: {}", e.0);
                continue;
            }
        };
        match sent {
            Ok(resp) if resp.status().is_success() => {
                let response: SetupResponse =
                    serde_json::from_slice(&read_capped(resp, MAX_ANSWER).await?)?;
                return links
                    .finish(joining, &response)
                    .map_err(|why| anyhow::anyhow!("their answer was not valid: {why:?}"));
            }
            Ok(resp) => last = anyhow::anyhow!("{url}: refused ({})", resp.status()),
            Err(e) => last = anyhow::anyhow!("{url}: {e}"),
        }
    }
    Err(last)
}

/// A signed request to the peer's link service, at the first link URL in
/// their offer that answers.
pub async fn call(
    link: &Link,
    method: reqwest::Method,
    rest: &str,
    body: Option<serde_json::Value>,
) -> anyhow::Result<reqwest::Response> {
    call_on(link, method, rest, body, false).await
}

/// [`call`] for a transfer (a blob): no total timeout, only an idle one,
/// so a file that takes minutes over Bluetooth still arrives.
pub async fn call_transfer(link: &Link, rest: &str) -> anyhow::Result<reqwest::Response> {
    call_on(link, reqwest::Method::GET, rest, None, true).await
}

async fn call_on(
    link: &Link,
    method: reqwest::Method,
    rest: &str,
    body: Option<serde_json::Value>,
    transfer: bool,
) -> anyhow::Result<reqwest::Response> {
    let keys = link.keys();
    let urls: Vec<String> = link
        .services()
        .into_iter()
        .filter(|s| s.kind == "link")
        .map(|s| s.url)
        .take(MAX_LINK_URLS)
        .collect();
    let body = body.map(|b| serde_json::to_vec(&b)).transpose()?;
    let mut last = anyhow::anyhow!("the peer offers no link URL");
    for base in urls {
        let url = format!("{base}/{rest}");
        if !dialable(&url) {
            last = anyhow::anyhow!("{url}: not dialled");
            continue;
        }
        let req = match client_of(&url, transfer).request(method.clone(), &url) {
            Ok(req) => req,
            Err(e) => {
                last = anyhow::anyhow!("{url}: {}", e.0);
                continue;
            }
        };
        let signed = body.as_deref().unwrap_or_default();
        let req = req.header(
            "authorization",
            http_auth(&keys, method.as_str(), &url, signed),
        );
        let req = match &body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(b.clone()),
            None => req,
        };
        match req.send().await {
            Ok(resp) => return Ok(resp),
            Err(e) => last = anyhow::anyhow!("{url}: {e}"),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    const BASE: &str = "http://alice.fips:4873";

    #[test]
    fn blob_sends_are_held_to_a_budget_in_all_and_per_link() {
        let sends = BlobSends::default();
        let big = BLOB_SEND_PER_LINK;
        let a = sends.start("a", big).unwrap();
        assert!(sends.start("a", 1).is_none(), "a link's share is full");
        let b = sends.start("b", BLOB_SEND_BUDGET - big).unwrap();
        assert!(sends.start("c", 1).is_none(), "the budget is full");
        drop(a);
        let a = sends.start("a", 1).unwrap();
        assert!(sends.start("c", big - 1).is_some());
        drop((a, b));
        assert_eq!(sends.held.lock().unwrap().total, 0);
        assert!(sends.held.lock().unwrap().by_link.is_empty());
    }

    fn service() -> LinkService {
        let d = std::env::temp_dir().join(format!("myco-linksvc-{}", super::super::id::token()));
        std::fs::create_dir_all(&d).unwrap();
        LinkService {
            links: Arc::new(Links::open(&d)),
            neighbors: Arc::default(),
            bases: vec![BASE.into()],
            nearby: Arc::default(),
            blob_sends: Arc::default(),
        }
    }

    async fn send(svc: &LinkService, req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let resp = routes(svc.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    fn post_json(path: &str, body: &impl Serialize, auth: Option<String>) -> Request<Body> {
        let mut b = Request::post(path).header("content-type", "application/json");
        if let Some(a) = auth {
            b = b.header("authorization", a);
        }
        b.body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    }

    /// Alice invites, Bob joins over the routes; returns Bob's side.
    async fn linked(svc: &LinkService, home: &Shared) -> Link {
        let offer = svc.invite(vec![home.clone()], 600);
        assert_eq!(offer.link, [format!("{BASE}/nh/{}", offer.pk)]);
        let bob = Links::open(
            &std::env::temp_dir().join(format!("myco-linksvc-bob-{}", super::super::id::token())),
        );
        let url = &offer.link[0];
        let (request, joining) = Links::join(
            &offer,
            url,
            vec![home.id],
            &|_| OfferContent::default(),
            None,
        )
        .unwrap();
        let (status, body) = send(
            svc,
            post_json(&format!("/nh/{}/setup", offer.pk), &request, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let response: SetupResponse = serde_json::from_value(body).unwrap();
        bob.finish(joining, &response).unwrap()
    }

    fn home() -> Shared {
        Shared {
            id: NeighborhoodId::random(),
            name: "Home".into(),
        }
    }

    #[test]
    fn presence_success_keeps_the_regular_tick() {
        let now = tokio::time::Instant::now();
        let urls = vec!["http://peer/old".to_string()];
        let mut retry = PresenceRetry::new(urls.clone(), now);
        assert!(retry.start(urls.clone(), now));
        retry.finish(now + std::time::Duration::from_millis(1), true);
        assert!(
            retry.start(urls, now + PRESENCE_EVERY),
            "a fast success must not skip the 30s sweep"
        );
    }

    #[test]
    fn presence_backoff_is_capped_and_new_endpoints_reset_it() {
        let mut now = tokio::time::Instant::now();
        let urls = vec!["http://peer/old".to_string()];
        let mut retry = PresenceRetry::new(urls.clone(), now);
        for seconds in [60, 120, 240, 480, 600, 600] {
            assert!(retry.start(urls.clone(), now));
            assert!(!retry.start(urls.clone(), now));
            retry.finish(now, false);
            let delay = std::time::Duration::from_secs(seconds);
            assert!(!retry.start(
                urls.clone(),
                now + delay - std::time::Duration::from_millis(1)
            ));
            now += delay;
        }
        let fresh = vec!["http://peer/new".to_string()];
        assert!(retry.start(fresh.clone(), now));
        assert!(
            !retry.start(urls, now),
            "endpoint changes cannot overlap an in-flight request"
        );
        retry.finish(now, true);
        assert_eq!(retry.delay, PRESENCE_RETRY_FIRST);
        assert!(retry.start(fresh, now + PRESENCE_EVERY));
    }

    #[tokio::test]
    async fn presence_failure_skips_the_next_regular_tick() {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().fallback(move || {
                    let count = count.clone();
                    async move {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }),
            )
            .await
            .unwrap();
        });
        let mut svc = service();
        svc.bases = vec![base];
        let _bob = linked_at(&svc, &home()).await;
        let presence = tokio::spawn(keep_in_touch(svc.links.clone(), Arc::default()));
        // Real loopback HTTP: no replacement for the scheduler or call path.
        tokio::time::sleep(std::time::Duration::from_secs(32)).await;
        let attempts = requests.load(std::sync::atomic::Ordering::SeqCst);
        presence.abort();
        server.abort();
        assert_eq!(
            attempts, 1,
            "a failed presence check must back off beyond 30s"
        );
    }

    #[test]
    fn coming_on_screen_clears_presence_backoff() {
        let now = tokio::time::Instant::now();
        let urls = vec!["http://peer/old".to_string()];
        let mut retry = PresenceRetry::new(urls.clone(), now);
        let mut now = now;
        for seconds in [60, 120, 240] {
            assert!(retry.start(urls.clone(), now));
            retry.finish(now, false);
            if seconds < 240 {
                now += std::time::Duration::from_secs(seconds);
            }
        }
        // Third failure: the next check is 240s away.
        assert!(!retry.start(urls.clone(), now), "backed off");
        retry.wake(now);
        assert!(retry.start(urls.clone(), now), "checked at once on wake");
        retry.finish(now, false);
        assert_eq!(
            retry.next,
            now + PRESENCE_RETRY_FIRST,
            "backoff starts over from the first step"
        );
    }

    #[tokio::test]
    async fn presence_wake_checks_a_backed_off_peer_at_once() {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().fallback(move || {
                    let count = count.clone();
                    async move {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }),
            )
            .await
            .unwrap();
        });
        let mut svc = service();
        svc.bases = vec![base];
        let _bob = linked_at(&svc, &home()).await;
        let wake = Arc::new(tokio::sync::Notify::new());
        let presence = tokio::spawn(keep_in_touch(svc.links.clone(), wake.clone()));
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let first = requests.load(std::sync::atomic::Ordering::SeqCst);
        // The failed check backs off 60s; coming on screen skips that.
        wake.notify_one();
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let after = requests.load(std::sync::atomic::Ordering::SeqCst);
        presence.abort();
        server.abort();
        assert_eq!(first, 1, "the first sweep checks at once");
        assert_eq!(after, 2, "coming on screen checks a backed-off peer now");
    }

    #[tokio::test]
    async fn presence_stalled_bodies_do_not_back_off_reachable_peers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let failing = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut svc = service();
        svc.bases = vec![
            format!("http://{}", failing.local_addr().unwrap()),
            format!("http://{}", listener.local_addr().unwrap()),
        ];
        let _bob = linked_at(&svc, &home()).await;
        let alice = svc.links.all().pop().unwrap();
        let before = svc.links.last_seen(&alice.id);
        let failed_endpoint = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = failing.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                connections.spawn(async move {
                    // Consume part of the total budget before falling through
                    // to the answering endpoint. Its own 60s HTTP timeout must
                    // not preempt the scheduler's 90s total timeout.
                    tokio::time::sleep(std::time::Duration::from_secs(40)).await;
                    drop(socket);
                });
            }
        });
        let server = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                connections.spawn(async move {
                    let mut request = [0; 8192];
                    let _request_len = socket.read(&mut request).await.unwrap();
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
                        .await
                        .unwrap();
                    // Never send the body: only the total call timeout can
                    // release the scheduler's in-flight reservation.
                    let _ = socket.read(&mut request).await;
                });
            }
        });
        let started = tokio::time::Instant::now();
        let presence = tokio::spawn(keep_in_touch(svc.links.clone(), Arc::default()));
        tokio::time::timeout(std::time::Duration::from_secs(50), async {
            while svc.links.last_seen(&alice.id) == before {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("successful headers must be observed");

        tokio::time::sleep_until(started + CALL_TIMEOUT - std::time::Duration::from_secs(1)).await;
        let before_timeout = requests.load(Ordering::SeqCst);
        // Cross the total timeout and the next regular sweep, allowing a
        // sweep at the timeout boundary to run before reservation cleanup.
        tokio::time::sleep(PRESENCE_EVERY + std::time::Duration::from_secs(3)).await;
        let after_timeout = requests.load(Ordering::SeqCst);
        let reachable_after_timeout = svc.links.reachable(&alice.id);
        if after_timeout < 2 {
            presence.abort();
            server.abort();
            failed_endpoint.abort();
        }
        assert_eq!(
            before_timeout, 1,
            "stalled bodies must remain single flight"
        );
        assert!(
            after_timeout >= 2,
            "successful headers must permit a new check by the first sweep after timeout; got {after_timeout} requests"
        );
        assert!(
            reachable_after_timeout,
            "an answering peer must remain reachable"
        );

        // A second timeout must not escalate to exponential unavailability
        // backoff either. This spans two full reachability windows.
        tokio::time::sleep(CALL_TIMEOUT + PRESENCE_EVERY + std::time::Duration::from_secs(2)).await;
        let after_second_timeout = requests.load(Ordering::SeqCst);
        let still_reachable = svc.links.reachable(&alice.id);
        presence.abort();
        server.abort();
        failed_endpoint.abort();
        assert!(
            after_second_timeout >= 3,
            "body stalls must not escalate backoff"
        );
        assert!(
            still_reachable,
            "repeated successful headers must keep the peer reachable"
        );
    }

    #[tokio::test]
    async fn presence_marks_seen_before_response_body_completes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut svc = service();
        svc.bases = vec![format!("http://{}", listener.local_addr().unwrap())];
        let _bob = linked_at(&svc, &home()).await;
        let alice = svc.links.all().pop().unwrap();
        let before = svc.links.last_seen(&alice.id);
        let headers_sent = Arc::new(tokio::sync::Notify::new());
        let sent = headers_sent.clone();
        let release = Arc::new(tokio::sync::Notify::new());
        let unblock = release.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            let _request_len = socket.read(&mut request).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
                .await
                .unwrap();
            sent.notify_one();
            unblock.notified().await;
            socket.write_all(b"{}").await.unwrap();
        });
        let presence = tokio::spawn(keep_in_touch(svc.links.clone(), Arc::default()));
        tokio::time::timeout(std::time::Duration::from_secs(5), headers_sent.notified())
            .await
            .unwrap();
        let marked = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while svc.links.last_seen(&alice.id) == before {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        release.notify_one();
        presence.abort();
        server.await.unwrap();
        assert!(
            marked.is_ok(),
            "successful headers must mark presence without waiting for the body"
        );
    }

    #[tokio::test]
    async fn presence_completion_cannot_replace_a_changed_offer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let release = Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut svc = service();
        svc.bases = vec![format!("http://{}", listener.local_addr().unwrap())];
        let bob = linked_at(&svc, &home()).await;
        let alice = svc.links.all().pop().unwrap();
        let before = svc.links.last_seen(&alice.id);
        let old = serde_json::to_vec(&alice.peer_offer.clone().unwrap()).unwrap();
        let unblock = release.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            let _request_len = socket.read(&mut request).await.unwrap();
            socket
                .write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", old.len()).as_bytes(),
                )
                .await
                .unwrap();
            unblock.notified().await;
            socket.write_all(&old).await.unwrap();
        });
        let links = svc.links.clone();
        let checked = alice.clone();
        let presence = tokio::spawn(async move { check_presence(&links, &checked).await });
        // Headers have been processed, but the old offer body is still blocked.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while svc.links.last_seen(&alice.id) == before {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let fresh = super::super::link::sign_offer(&bob.keys(), &OfferContent::default(), None);
        assert!(svc.links.update_offer(&alice.id, fresh.clone()));
        release.notify_one();
        // A joined exchange is an explicit completion barrier, not a sleep or
        // an optional watcher timeout that could pass before the stale write.
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), presence)
            .await
            .expect("old presence exchange must complete")
            .unwrap();
        server.await.unwrap();
        let kept = svc.links.all().pop().unwrap().peer_offer.unwrap();
        assert_eq!(
            kept.id, fresh.id,
            "an old presence response must not revert new endpoints"
        );
        assert!(
            !result,
            "stale completion must not count as current-generation success"
        );
    }

    async fn linked_at(svc: &LinkService, home: &Shared) -> Link {
        let offer = svc.invite(vec![home.clone()], 600);
        let bob = Links::open(
            &std::env::temp_dir().join(format!("myco-presence-bob-{}", super::super::id::token())),
        );
        let (request, joining) = Links::join(
            &offer,
            &offer.link[0],
            vec![home.id],
            &|pk| svc.offer(pk),
            None,
        )
        .unwrap();
        let (status, body) = send(
            svc,
            post_json(&format!("/nh/{}/setup", offer.pk), &request, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        bob.finish(joining, &serde_json::from_value(body).unwrap())
            .unwrap()
    }

    #[tokio::test]
    async fn a_link_is_set_up_over_the_routes_and_offers_our_endpoints() {
        let svc = service();
        let home = home();
        let bob = linked(&svc, &home).await;
        assert!(bob.neighborhoods.contains(&home.id));
        let kinds: Vec<_> = bob.services().into_iter().map(|s| s.kind).collect();
        assert_eq!(kinds, ["link", "relay"]);
        let relay = bob
            .services()
            .into_iter()
            .find(|s| s.kind == "relay")
            .unwrap();
        assert_eq!(
            relay.url,
            format!("ws://alice.fips:4873/nh/{}/relay", bob.peer)
        );
        assert_eq!(svc.links.all().len(), 1);
    }

    #[tokio::test]
    async fn a_bad_setup_says_only_refused() {
        let svc = service();
        let offer = svc.invite(vec![], 600);
        let (request, _) = Links::join(
            &offer,
            "http://elsewhere.example/nh/x",
            vec![],
            &|_| OfferContent::default(),
            None,
        )
        .unwrap();
        let (status, body) = send(
            &svc,
            post_json(&format!("/nh/{}/setup", offer.pk), &request, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, serde_json::json!({"error": "refused"}));
    }

    #[tokio::test]
    async fn the_offer_needs_the_peers_link_key() {
        let svc = service();
        let bob = linked(&svc, &home()).await;
        let path = format!("/nh/{}/offer", bob.peer);
        let url = format!("{BASE}{path}");
        let signed = |keys: &nostr::Keys| {
            Request::get(&path)
                .header("authorization", http_auth(keys, "GET", &url, b""))
                .body(Body::empty())
                .unwrap()
        };
        let (status, body) = send(&svc, signed(&bob.keys())).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            super::super::link::read_offer(&serde_json::from_value(body).unwrap(), &bob.peer)
                .is_some()
        );
        let (status, _) = send(&svc, signed(&nostr::Keys::generate())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn unchanged_offer_is_reused_across_presence_checks() {
        let svc = service();
        let bob = linked(&svc, &home()).await;
        let path = format!("/nh/{}/offer", bob.peer);
        let url = format!("{BASE}{path}");
        let request = || {
            Request::get(&path)
                .header("authorization", http_auth(&bob.keys(), "GET", &url, b""))
                .body(Body::empty())
                .unwrap()
        };
        let (status, first) = send(&svc, request()).await;
        assert_eq!(status, StatusCode::OK);
        // Cross a timestamp boundary so re-signing cannot look like reuse.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let (status, second) = send(&svc, request()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first, second, "unchanged offers must not be re-signed");
    }

    #[tokio::test]
    async fn cached_offer_still_requires_fresh_auth_and_a_live_link() {
        use base64::Engine as _;
        let svc = service();
        let bob = linked(&svc, &home()).await;
        let path = format!("/nh/{}/offer", bob.peer);
        let url = format!("{BASE}{path}");
        let request = |auth: String| {
            Request::get(&path)
                .header("authorization", auth)
                .body(Body::empty())
                .unwrap()
        };
        let auth = http_auth(&bob.keys(), "GET", &url, b"");
        assert_eq!(send(&svc, request(auth.clone())).await.0, StatusCode::OK);
        let stale =
            nostr::EventBuilder::new(nostr::Kind::from(super::super::link::K_HTTP_AUTH), "")
                .tags([
                    nostr::Tag::parse(["u", url.as_str()]).unwrap(),
                    nostr::Tag::parse(["method", "GET"]).unwrap(),
                ])
                .custom_created_at(nostr::Timestamp::from(1))
                .sign_with_keys(&bob.keys())
                .unwrap();
        let stale = format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&stale).unwrap())
        );
        for invalid in [
            auth, // replay, even though this link has a cached offer
            stale,
            "Nostr invalid".into(),
            http_auth(&nostr::Keys::generate(), "GET", &url, b""),
            http_auth(&bob.keys(), "POST", &url, b""),
            http_auth(&bob.keys(), "GET", &format!("{url}/wrong"), b""),
        ] {
            assert_eq!(send(&svc, request(invalid)).await.0, StatusCode::FORBIDDEN);
        }
        let missing = Request::get(&path).body(Body::empty()).unwrap();
        assert_eq!(send(&svc, missing).await.0, StatusCode::FORBIDDEN);
        assert_eq!(
            send(&svc, request(http_auth(&bob.keys(), "GET", &url, b"")))
                .await
                .0,
            StatusCode::OK
        );
        assert!(svc.links.end(&svc.links.all()[0].id));
        assert_eq!(
            send(&svc, request(http_auth(&bob.keys(), "GET", &url, b"")))
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn cached_offer_tracks_changed_endpoints_on_the_next_request() {
        let mut svc = service();
        let bob = linked(&svc, &home()).await;
        let path = format!("/nh/{}/offer", bob.peer);
        let url = format!("{BASE}{path}");
        let request = || {
            Request::get(&path)
                .header("authorization", http_auth(&bob.keys(), "GET", &url, b""))
                .body(Body::empty())
                .unwrap()
        };
        let (status, before) = send(&svc, request()).await;
        assert_eq!(status, StatusCode::OK);
        svc.bases.push("http://new.fips:4873".into());
        let (status, after) = send(&svc, request()).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(before["id"], after["id"]);
        let event = serde_json::from_value(after).unwrap();
        assert_eq!(
            super::super::link::read_offer(&event, &bob.peer),
            Some((svc.offer(&bob.peer), None))
        );
    }

    #[tokio::test]
    async fn removals_apply_and_additions_wait_for_the_user() {
        let svc = service();
        let home = home();
        let bob = linked(&svc, &home).await;
        let path = format!("/nh/{}/neighborhoods", bob.peer);
        let url = format!("{BASE}{path}");
        let club = Shared {
            id: NeighborhoodId::random(),
            name: "Club".into(),
        };
        let change = Change {
            add: vec![club.clone()],
            remove: vec![home.id],
        };
        let auth = http_auth(
            &bob.keys(),
            "POST",
            &url,
            &serde_json::to_vec(&change).unwrap(),
        );
        let (status, body) = send(&svc, post_json(&path, &change, Some(auth))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let changed: Changed = serde_json::from_value(body).unwrap();
        assert!(changed.n.is_empty(), "home removed");
        assert_eq!(changed.pending, [club.id], "club waits for the user");
        assert!(svc.links.all()[0].neighborhoods.is_empty());
    }

    #[tokio::test]
    async fn removing_the_last_neighborhood_ends_the_link() {
        let svc = service();
        let home = home();
        let bob = linked(&svc, &home).await;
        let path = format!("/nh/{}/neighborhoods", bob.peer);
        let change = Change {
            add: Vec::new(),
            remove: vec![home.id],
        };
        let body = serde_json::to_vec(&change).unwrap();
        let auth = http_auth(&bob.keys(), "POST", &format!("{BASE}{path}"), &body);
        let (status, _) = send(&svc, post_json(&path, &change, Some(auth))).await;
        assert_eq!(status, StatusCode::OK);
        assert!(svc.links.all().is_empty(), "nothing shared, so no link");
    }

    #[tokio::test]
    async fn a_peer_can_end_the_link() {
        let svc = service();
        let bob = linked(&svc, &home()).await;
        let path = format!("/nh/{}/end", bob.peer);
        let auth = http_auth(&bob.keys(), "POST", &format!("{BASE}{path}"), b"");
        let req = Request::post(&path)
            .header("authorization", auth)
            .body(Body::empty())
            .unwrap();
        let resp = routes(svc.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(svc.links.all().is_empty());
    }
}
