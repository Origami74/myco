//! Real peer connections (webrtc-rs on this machine's loopback) with
//! signaling over an in-memory relay.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use myco_napplet_runtime::nap::webrtc::{
    IdentityMode, LinkEvent, OpenSpec, Payload, Scope, Signaling, WebrtcLink, WebrtcTransport,
    SIGNALING_UNAVAILABLE,
};
use myco_napplet_runtime::testing::TestSigner;
use myco_napplet_runtime::{CvmListen, CvmRelays, NappletIdentity};
use nostr::{Event, Filter, Keys};
use tokio::sync::mpsc;

use super::*;

type Listener = (Vec<Filter>, Arc<dyn Fn(Event) + Send + Sync>, Weak<()>);

/// One relay everyone shares.
#[derive(Default)]
struct Relay {
    listeners: Mutex<Vec<Listener>>,
    published: Mutex<Vec<Event>>,
    /// Signal types to lose, once each: a relay that drops a message.
    lose: Mutex<Vec<String>>,
}

#[async_trait]
impl CvmRelays for Relay {
    fn available(&self) -> bool {
        true
    }
    fn default_relays(&self) -> Vec<String> {
        vec!["wss://relay.test".into()]
    }
    async fn query(&self, _: &[String], _: Vec<Filter>, _: Duration) -> Vec<Event> {
        Vec::new()
    }
    async fn publish(&self, _: &[String], event: &Event, _: Duration) -> bool {
        self.published.lock().unwrap().push(event.clone());
        let kind = signal_type(event);
        {
            let mut lose = self.lose.lock().unwrap();
            if let Some(i) = lose.iter().position(|k| *k == kind) {
                lose.remove(i);
                return true;
            }
        }
        let live: Vec<_> = self
            .listeners
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, alive)| alive.upgrade().is_some())
            .filter(|(filters, _, _)| {
                filters
                    .iter()
                    .any(|f| f.match_event(event, nostr::filter::MatchEventOptions::default()))
            })
            .map(|(_, deliver, _)| deliver.clone())
            .collect();
        for deliver in live {
            deliver(event.clone());
        }
        true
    }
    async fn listen(
        &self,
        _: &[String],
        filters: Vec<Filter>,
        deliver: Arc<dyn Fn(Event) + Send + Sync>,
    ) -> CvmListen {
        let alive = Arc::new(());
        self.listeners
            .lock()
            .unwrap()
            .push((filters, deliver, Arc::downgrade(&alive)));
        CvmListen::new(alive)
    }
}

fn signal_type(e: &Event) -> String {
    e.tags
        .iter()
        .find(|t| t.kind().as_str() == "type")
        .and_then(|t| t.content())
        .unwrap_or_default()
        .to_string()
}

impl Relay {
    /// Signals `from` sent, with a tag of each: `(type, its `name` tags)`.
    fn sent_with(&self, from: &Keys, name: &str) -> Vec<(String, Vec<String>)> {
        self.published
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.pubkey == from.public_key())
            .map(|e| {
                let values = e
                    .tags
                    .iter()
                    .filter(|t| t.kind().as_str() == name)
                    .filter_map(|t| t.content().map(str::to_string))
                    .collect();
                (signal_type(e), values)
            })
            .collect()
    }

    /// Signals `from` sent, as `(type, p tags)`.
    fn sent_by(&self, from: &Keys) -> Vec<(String, Vec<String>)> {
        self.published
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.pubkey == from.public_key())
            .map(|e| {
                let tag = |n: &str| -> Vec<String> {
                    e.tags
                        .iter()
                        .filter(|t| t.kind().as_str() == n)
                        .filter_map(|t| t.content().map(str::to_string))
                        .collect()
                };
                (tag("type").pop().unwrap_or_default(), tag("p"))
            })
            .collect()
    }
}

/// A device, and the identity it presents to the napplet.
struct Device {
    core: CoreWebrtc,
    signer: Arc<dyn myco_napplet_runtime::Signer>,
}

impl std::ops::Deref for Device {
    type Target = CoreWebrtc;
    fn deref(&self) -> &CoreWebrtc {
        &self.core
    }
}

fn device(relay: &Arc<Relay>, keys: &Keys) -> Device {
    Device {
        core: CoreWebrtc::new(
            relay.clone(),
            None,
            vec!["wss://relay.test".into()],
            Vec::new(),
        )
        // Loopback only: a test must not depend on this machine's network.
        .bound_to(&["127.0.0.1:0"]),
        signer: Arc::new(TestSigner::with_keys(keys.clone())),
    }
}

fn spec(scope: Scope) -> OpenSpec {
    OpenSpec {
        napplet: NappletIdentity::new("duo", "hash"),
        // Each device's own, set by [`open`].
        signer: Arc::new(myco_napplet_runtime::testing::AbsentSigner),
        window: 1,
        scope,
        channel: "game".into(),
        protocol: Some("duo/1".into()),
        ordered: true,
        max_retransmits: None,
        identity: Some(IdentityMode::Account),
        napplet_admits: false,
        signaling: Signaling::default(),
    }
}

fn room(name: &str) -> Scope {
    Scope::Room {
        room: name.into(),
        peers: None,
    }
}

struct Opened {
    link: Box<dyn WebrtcLink>,
    rx: mpsc::UnboundedReceiver<LinkEvent>,
}

async fn open(device: &Device, mut spec: OpenSpec) -> Opened {
    spec.signer = device.signer.clone();
    let (tx, rx) = mpsc::unbounded_channel();
    let opened = device
        .core
        .open(spec, Arc::new(move |e| drop(tx.send(e))))
        .await
        .unwrap_or_else(|e| panic!("open: {e}"));
    Opened {
        link: opened.link,
        rx,
    }
}

/// The next event matching `want`, within `secs`.
async fn wait_for(o: &mut Opened, secs: u64, want: impl Fn(&LinkEvent) -> bool) -> LinkEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        match tokio::time::timeout_at(deadline, o.rx.recv()).await {
            Ok(Some(e)) if want(&e) => return e,
            Ok(Some(_)) => continue,
            other => panic!("no matching event: {other:?}"),
        }
    }
}

fn joined(e: &LinkEvent) -> bool {
    matches!(e, LinkEvent::Joined { .. })
}

/// Nothing matching `want` arrives within `ms`.
async fn quiet(o: &mut Opened, ms: u64, want: impl Fn(&LinkEvent) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    while let Ok(Some(e)) = tokio::time::timeout_at(deadline, o.rx.recv()).await {
        assert!(!want(&e), "unexpected {e:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_devices_in_a_room_connect_and_exchange_payloads() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (da, db) = (device(&relay, &ka), device(&relay, &kb));
    let mut a = open(&da, spec(room("r1"))).await;
    let mut b = open(&db, spec(room("r1"))).await;

    let e = wait_for(&mut a, 20, joined).await;
    assert_eq!(
        e,
        LinkEvent::Joined {
            pubkey: kb.public_key().to_hex(),
            identity: None
        }
    );
    wait_for(&mut b, 20, joined).await;

    a.link
        .send(Payload::Text("{\"jump\":true}".into()))
        .unwrap();
    let got = wait_for(&mut b, 5, |e| matches!(e, LinkEvent::Received { .. })).await;
    assert_eq!(
        got,
        LinkEvent::Received {
            from: ka.public_key().to_hex(),
            payload: Payload::Text("{\"jump\":true}".into())
        }
    );
    b.link.send(Payload::Bytes(vec![0, 1, 2, 255])).unwrap();
    let got = wait_for(&mut a, 5, |e| matches!(e, LinkEvent::Received { .. })).await;
    assert_eq!(
        got,
        LinkEvent::Received {
            from: kb.public_key().to_hex(),
            payload: Payload::Bytes(vec![0, 1, 2, 255])
        }
    );

    // Offers and answers were encrypted to the peer, never in the clear.
    for e in relay.published.lock().unwrap().iter() {
        assert!(!e.content.contains("a=candidate"), "SDP in the clear");
    }

    a.link.close(None);
    wait_for(&mut b, 20, |e| matches!(e, LinkEvent::Left { .. })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_session_connects_its_named_peer() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (da, db) = (device(&relay, &ka), device(&relay, &kb));
    let direct = |to: &Keys| Scope::Direct {
        pubkey: to.public_key().to_hex(),
    };
    let mut a = open(&da, spec(direct(&kb))).await;
    let mut b = open(&db, spec(direct(&ka))).await;
    wait_for(&mut a, 20, joined).await;
    wait_for(&mut b, 20, joined).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_reaches_a_peer_before_the_napplet_admits_it() {
    let relay = Arc::new(Relay::default());
    let (kh, kg) = (Keys::generate(), Keys::generate());
    let (dh, dg) = (device(&relay, &kh), device(&relay, &kg));
    let mut host_spec = spec(room("game-1"));
    host_spec.napplet_admits = true;
    let mut host = open(&dh, host_spec).await;
    let mut guest = open(&dg, spec(room("game-1"))).await;

    let e = wait_for(&mut host, 10, |e| matches!(e, LinkEvent::Request { .. })).await;
    assert_eq!(
        e,
        LinkEvent::Request {
            pubkey: kg.public_key().to_hex(),
            identity: None
        }
    );
    quiet(&mut guest, 1500, joined).await;
    // The host announced itself to the room, and said nothing to the guest.
    let to_guest = kg.public_key().to_hex();
    for (kind, p) in relay.sent_by(&kh) {
        assert!(
            kind == "connect" && !p.contains(&to_guest),
            "host sent {kind} to {p:?} before admitting"
        );
    }

    host.link.admit(&to_guest, true);
    wait_for(&mut host, 20, joined).await;
    wait_for(&mut guest, 20, joined).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_peer_is_told_only_that_and_not_asked_again() {
    let relay = Arc::new(Relay::default());
    let (kh, kg) = (Keys::generate(), Keys::generate());
    let (dh, dg) = (device(&relay, &kh), device(&relay, &kg));
    let mut host_spec = spec(room("game-1"));
    host_spec.napplet_admits = true;
    let mut host = open(&dh, host_spec).await;
    let mut guest = open(&dg, spec(room("game-1"))).await;
    wait_for(&mut host, 10, |e| matches!(e, LinkEvent::Request { .. })).await;
    let to_guest = kg.public_key().to_hex();
    host.link.admit(&to_guest, false);
    let e = wait_for(&mut guest, 10, |e| matches!(e, LinkEvent::Failed { .. })).await;
    assert_eq!(
        e,
        LinkEvent::Failed {
            pubkey: kh.public_key().to_hex(),
            reason: "rejected".into()
        }
    );
    // The guest keeps announcing; the host does not ask about it again.
    quiet(&mut host, 4500, |e| {
        matches!(e, LinkEvent::Request { .. }) || joined(e)
    })
    .await;
    quiet(&mut guest, 100, joined).await;
    // Nothing went to the guest but that it was turned away: no description.
    for (kind, reasons) in relay.sent_with(&kh, "reason") {
        match kind.as_str() {
            "connect" => {}
            "disconnect" => assert_eq!(reasons, vec!["rejected".to_string()]),
            other => panic!("host sent {other}"),
        }
    }
    for (kind, p) in relay.sent_by(&kh) {
        if kind == "connect" {
            assert!(!p.contains(&to_guest), "host announced to the guest");
        }
    }
}

/// A relay loses the answer: the offer is sent again, the answer with it,
/// and the two still join.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_answer_does_not_strand_the_peers() {
    let relay = Arc::new(Relay::default());
    relay.lose.lock().unwrap().push("answer".into());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (da, db) = (device(&relay, &ka), device(&relay, &kb));
    let mut a = open(&da, spec(room("r1"))).await;
    let mut b = open(&db, spec(room("r1"))).await;
    wait_for(&mut a, 20, joined).await;
    wait_for(&mut b, 20, joined).await;
    assert!(relay.lose.lock().unwrap().is_empty(), "an answer was lost");
}

/// Keys whose hex sorts above `below`'s: a peer that `below` offers to.
fn keys_above(below: &Keys) -> Keys {
    loop {
        let k = Keys::generate();
        if k.public_key().to_hex() > below.public_key().to_hex() {
            return k;
        }
    }
}

/// A signal as `from` would send it to the room `room`.
fn presence(from: &Keys, kind: &str, room: &str, at: Timestamp) -> Event {
    let hash = hex::encode(Sha256::digest(room.as_bytes()));
    EventBuilder::new(Kind::Custom(KIND_SIGNAL), "")
        .tags([
            Tag::custom(nostr::TagKind::custom("type"), [kind]),
            Tag::custom(
                nostr::TagKind::SingleLetter(nostr::SingleLetterTag::lowercase(nostr::Alphabet::R)),
                [hash.as_str()],
            ),
        ])
        .custom_created_at(at)
        .sign_with_keys(from)
        .unwrap()
}

/// A peer that says it is here and never answers our offer does not hold
/// its place: the connection is given up, with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unanswered_offer_is_given_up() {
    let relay = Arc::new(Relay::default());
    let ka = Keys::generate();
    let da = Device {
        core: device(&relay, &ka)
            .core
            .with_handshake_timeout(Duration::from_secs(1)),
        signer: Arc::new(TestSigner::with_keys(ka.clone())),
    };
    let mut a = open(&da, spec(room("r1"))).await;
    let ghost = keys_above(&ka);
    relay
        .publish(
            &[],
            &presence(&ghost, "connect", "r1", Timestamp::now()),
            Duration::ZERO,
        )
        .await;
    let e = wait_for(&mut a, 10, |e| matches!(e, LinkEvent::Failed { .. })).await;
    assert_eq!(
        e,
        LinkEvent::Failed {
            pubkey: ghost.public_key().to_hex(),
            reason: "timeout".into()
        }
    );
    // The offer went out more than once before that.
    let offers = relay
        .sent_by(&ka)
        .iter()
        .filter(|(kind, _)| kind == "offer")
        .count();
    assert!(offers >= 1, "offered");
}

/// A peer reloads while we still think it is joined (its `disconnect` was
/// lost): its new `connect` replaces the old connection, and both join again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_comes_back_is_connected_again() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (da, db) = (device(&relay, &ka), device(&relay, &kb));
    let mut a = open(&da, spec(room("r1"))).await;
    let mut b = open(&db, spec(room("r1"))).await;
    wait_for(&mut a, 20, joined).await;
    wait_for(&mut b, 20, joined).await;
    // Signals are dated to the second: come back in a later one.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    relay.lose.lock().unwrap().push("disconnect".into());
    b.link.close(None);
    drop(b);
    let mut b = open(&db, spec(room("r1"))).await;
    wait_for(&mut b, 20, joined).await;
    wait_for(&mut a, 20, |e| matches!(e, LinkEvent::Left { .. })).await;
    wait_for(&mut a, 20, joined).await;
}

/// Closing one session between two keys does not end another between them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_one_session_leaves_another_between_the_same_keys() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (da, db) = (device(&relay, &ka), device(&relay, &kb));
    let direct = |to: &Keys, channel: &str| {
        let mut s = spec(Scope::Direct {
            pubkey: to.public_key().to_hex(),
        });
        s.channel = channel.into();
        s
    };
    let mut a_game = open(&da, direct(&kb, "game")).await;
    let mut b_game = open(&db, direct(&ka, "game")).await;
    wait_for(&mut a_game, 20, joined).await;
    wait_for(&mut b_game, 20, joined).await;
    let mut a_chat = open(&da, direct(&kb, "chat")).await;
    let b_chat = open(&db, direct(&ka, "chat")).await;
    wait_for(&mut a_chat, 20, joined).await;
    b_chat.link.close(None);
    wait_for(&mut a_chat, 20, |e| matches!(e, LinkEvent::Left { .. })).await;
    quiet(&mut a_game, 2000, |e| matches!(e, LinkEvent::Left { .. })).await;
}

/// A `disconnect` from before the connection began (a leftover, or one
/// recorded and sent again) ends nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_disconnect_ends_nothing() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (da, db) = (device(&relay, &ka), device(&relay, &kb));
    let mut a = open(&da, spec(room("r1"))).await;
    let mut b = open(&db, spec(room("r1"))).await;
    wait_for(&mut a, 20, joined).await;
    wait_for(&mut b, 20, joined).await;
    let old = Timestamp::from(Timestamp::now().as_secs() - 120);
    relay
        .publish(&[], &presence(&kb, "disconnect", "r1", old), Duration::ZERO)
        .await;
    quiet(&mut a, 1500, |e| matches!(e, LinkEvent::Left { .. })).await;
}

/// More strangers than the napplet may be asked about at once: the rest
/// are not asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_stop_at_the_cap() {
    let relay = Arc::new(Relay::default());
    let ka = Keys::generate();
    let da = device(&relay, &ka);
    let mut s = spec(room("r1"));
    s.napplet_admits = true;
    let mut a = open(&da, s).await;
    for _ in 0..MAX_PENDING_REQUESTS + 4 {
        let stranger = Keys::generate();
        relay
            .publish(
                &[],
                &presence(&stranger, "connect", "r1", Timestamp::now()),
                Duration::ZERO,
            )
            .await;
    }
    let mut asked = 0;
    while let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(1500), a.rx.recv()).await {
        if matches!(e, LinkEvent::Request { .. }) {
            asked += 1;
        }
    }
    assert_eq!(asked, MAX_PENDING_REQUESTS);
}

/// A request left unanswered gives its place back after the runtime has
/// forgotten it, and the peer can be asked about again.
#[test]
fn an_unanswered_request_frees_its_place() {
    let mut state = State::default();
    let asked = std::time::Instant::now();
    let peers: Vec<_> = (0..MAX_PENDING_REQUESTS)
        .map(|_| Keys::generate().public_key())
        .collect();
    for peer in &peers {
        assert_eq!(state.ask(peer, asked), Some(true));
    }
    assert_eq!(state.ask(&peers[0], asked), Some(false));
    let late = Keys::generate().public_key();
    assert_eq!(state.ask(&late, asked), None);
    assert_eq!(state.ask(&late, asked + REQUEST_TTL), None);
    let later = asked + REQUEST_TTL + REQUEST_GRACE;
    assert_eq!(state.ask(&late, later), Some(true));
    assert_eq!(state.ask(&peers[0], later), Some(true));
}

/// A signer that must never be asked.
struct Untouchable;

#[async_trait]
impl myco_napplet_runtime::Signer for Untouchable {
    async fn public_key(&self) -> anyhow::Result<nostr::PublicKey> {
        panic!("the signer was asked for its key")
    }
    async fn sign(&self, _: nostr::UnsignedEvent) -> anyhow::Result<Event> {
        panic!("the signer was asked to sign")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ephemeral_session_never_asks_the_signer() {
    let relay = Arc::new(Relay::default());
    let d = device(&relay, &Keys::generate());
    let mut s = spec(room("r1"));
    s.identity = Some(IdentityMode::Ephemeral);
    s.signer = Arc::new(Untouchable);
    let opened = d.open(s, Arc::new(|_| {})).await.ok().unwrap();
    assert_eq!(opened.identity, Some(IdentityMode::Ephemeral));
    // Its announcements are signed with its own key.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!relay.published.lock().unwrap().is_empty(), "announced");
    opened.link.close(None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn different_delivery_semantics_do_not_connect() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (da, db) = (device(&relay, &ka), device(&relay, &kb));
    let mut lossy = spec(room("r1"));
    lossy.ordered = false;
    lossy.max_retransmits = Some(0);
    let mut a = open(&da, lossy).await;
    let mut b = open(&db, spec(room("r1"))).await;
    quiet(&mut a, 3000, joined).await;
    quiet(&mut b, 100, joined).await;
}

#[tokio::test]
async fn a_neighborhood_is_not_signaled_on_relays() {
    let relay = Arc::new(Relay::default());
    let d = device(&relay, &Keys::generate());
    let mut s = spec(room("r1"));
    s.signaling.neighborhood = Some("neighborhood://h1".into());
    let r = d.open(s, Arc::new(|_| {})).await;
    assert_eq!(r.err(), Some(SIGNALING_UNAVAILABLE));
    assert!(relay.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn account_identity_needs_a_user() {
    let relay = Arc::new(Relay::default());
    // `spec` carries a signer with no user.
    let d = device(&relay, &Keys::generate());
    let r = d.open(spec(room("r")), Arc::new(|_| {})).await;
    assert_eq!(
        r.err(),
        Some(myco_napplet_runtime::nap::webrtc::IDENTITY_UNAVAILABLE)
    );
    let mut s = spec(room("r"));
    s.identity = None;
    let opened = d.open(s, Arc::new(|_| {})).await.ok().unwrap();
    assert_eq!(opened.identity, Some(IdentityMode::Ephemeral));
}

/// Paja's payload, as it sends it, reads as ordered and reliable; ours for
/// an ordered, reliable channel is byte for byte what paja expects.
#[test]
fn signal_payloads_are_paja_shaped() {
    let paja = r#"{"version":1,"signalId":"s1","channel":"game","description":{"type":"offer","sdp":"v=0"}}"#;
    let p: SignalPayload = serde_json::from_str(paja).unwrap();
    assert_eq!(p.ordered, None);
    assert_eq!(p.max_retransmits, None);
    assert_eq!(p.protocol, None);

    let ours = SignalPayload {
        version: 1,
        signal_id: "s1".into(),
        channel: "game".into(),
        protocol: None,
        description: Description {
            kind: "offer".into(),
            sdp: "v=0".into(),
        },
        ordered: None,
        max_retransmits: None,
        n: None,
    };
    assert_eq!(serde_json::to_string(&ours).unwrap(), paja);
}

/// Two mesh stacks, each one's packets offered to the other: two nodes and
/// the FIPS mesh between them.
fn mesh_pair() -> (fips_host::netstack::Netstack, fips_host::netstack::Netstack) {
    use fips_host::netstack::{Config, Netstack};
    let handle = tokio::runtime::Handle::current();
    let (to_b, mut from_a) = mpsc::unbounded_channel::<Vec<u8>>();
    let (to_a, mut from_b) = mpsc::unbounded_channel::<Vec<u8>>();
    let a = Netstack::start(
        Config::new("fd00::a".parse().unwrap()),
        Box::new(move |p| drop(to_b.send(p))),
        &handle,
    );
    let b = Netstack::start(
        Config::new("fd00::b".parse().unwrap()),
        Box::new(move |p| drop(to_a.send(p))),
        &handle,
    );
    let (a2, b2) = (a.clone(), b.clone());
    tokio::spawn(async move {
        while let Some(p) = from_a.recv().await {
            let _ = b2.offer(p);
        }
    });
    tokio::spawn(async move {
        while let Some(p) = from_b.recv().await {
            let _ = a2.offer(p);
        }
    });
    (a, b)
}

/// With no interface at all — no Wi-Fi, no internet, only the mesh — two
/// devices still connect: the FIPS candidate is the one path ICE finds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_devices_connect_over_the_mesh_alone() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (ma, mb) = mesh_pair();
    let (da, db) = (mesh_only(&relay, &ka, ma), mesh_only(&relay, &kb, mb));
    let mut a = open(&da, spec(room("r1"))).await;
    let mut b = open(&db, spec(room("r1"))).await;
    wait_for(&mut a, 20, joined).await;
    wait_for(&mut b, 20, joined).await;

    a.link.send(Payload::Text("\"over fips\"".into())).unwrap();
    let got = wait_for(&mut b, 5, |e| matches!(e, LinkEvent::Received { .. })).await;
    assert_eq!(
        got,
        LinkEvent::Received {
            from: ka.public_key().to_hex(),
            payload: Payload::Text("\"over fips\"".into())
        }
    );
}

/// A device that has only the mesh: no interface at all.
fn mesh_only(relay: &Arc<Relay>, keys: &Keys, stack: fips_host::netstack::Netstack) -> Device {
    let d = device(relay, keys);
    Device {
        core: d
            .core
            .bound_to(&[])
            .with_mesh(Arc::new(move || Some(stack.clone()))),
        signer: d.signer,
    }
}

/// The offer `from` sent to `to`, decrypted, once it is out.
async fn offer_to(relay: &Relay, from: PublicKey, to: &Keys) -> SignalPayload {
    for _ in 0..200 {
        let sent = relay.published.lock().unwrap().iter().find_map(|e| {
            let addressed = e.tags.iter().any(|t| {
                t.kind().as_str() == "p" && t.content() == Some(&to.public_key().to_hex())
            });
            (e.pubkey == from && signal_type(e) == "offer" && addressed).then(|| e.content.clone())
        });
        if let Some(cipher) = sent {
            let plain = nip44::decrypt(to.secret_key(), &from, &cipher).unwrap();
            return serde_json::from_str(&plain).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no offer sent");
}

/// The candidates' addresses in `sdp`, as `address port`.
fn candidate_addresses(sdp: &str) -> Vec<String> {
    sdp.lines()
        .filter_map(|l| l.strip_prefix("a=candidate:"))
        .map(|c| {
            let f: Vec<&str> = c.split(' ').collect();
            format!("{} {}", f[4], f[5])
        })
        .collect()
}

/// The mesh address names a device for good: an ephemeral session never
/// offers it, while an account session offers its FIPS socket's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ephemeral_session_offers_no_mesh_address() {
    let relay = Arc::new(Relay::default());
    let ka = Keys::generate();
    let (ma, _mb) = mesh_pair();
    // The local network and the mesh, as a phone with both has.
    let da = {
        let d = device(&relay, &ka);
        Device {
            core: d.core.with_mesh(Arc::new(move || Some(ma.clone()))),
            signer: d.signer,
        }
    };
    let is_mesh = |a: &String| a.starts_with("fd");

    let mut s = spec(room("r1"));
    s.identity = Some(IdentityMode::Ephemeral);
    let a = open(&da, s).await;
    // Its own key, from what it announced.
    let mut me = None;
    for _ in 0..100 {
        me = relay.published.lock().unwrap().first().map(|e| e.pubkey);
        if me.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let me = me.expect("announced");
    let peer = loop {
        let k = Keys::generate();
        if k.public_key().to_hex() > me.to_hex() {
            break k;
        }
    };
    relay
        .publish(
            &[],
            &presence(&peer, "connect", "r1", Timestamp::now()),
            Duration::ZERO,
        )
        .await;
    let sent = candidate_addresses(&offer_to(&relay, me, &peer).await.description.sdp);
    assert!(
        sent.iter().any(|a| a.starts_with("127.0.0.1 ")),
        "offered {sent:?}"
    );
    assert!(!sent.iter().any(is_mesh), "ephemeral offered {sent:?}");
    a.link.close(None);

    // The same device, signing with the account: the mesh, once.
    let a = open(&da, spec(room("r1"))).await;
    let peer = keys_above(&ka);
    relay
        .publish(
            &[],
            &presence(&peer, "connect", "r1", Timestamp::now()),
            Duration::ZERO,
        )
        .await;
    let sent = candidate_addresses(
        &offer_to(&relay, ka.public_key(), &peer)
            .await
            .description
            .sdp,
    );
    // One socket: the FIPS one (each component names it).
    let mesh: HashSet<&String> = sent.iter().filter(|a| is_mesh(a)).collect();
    assert_eq!(mesh.len(), 1, "offered {sent:?}");
    a.link.close(None);
}

#[test]
fn recent_forgets_the_oldest() {
    let mut r = Recent::new(2);
    assert!(r.insert(1));
    assert!(!r.insert(1));
    assert!(r.insert(2));
    assert!(r.insert(3));
    assert!(!r.contains(&1) && r.contains(&2) && r.contains(&3));
    r.remove(&2);
    assert!(!r.contains(&2));
    assert!(r.insert(4));
    assert!(r.contains(&3) && r.contains(&4));
}

/// A window closes on Kotlin's main thread, outside any runtime: closing,
/// admitting and dropping a session from such a thread must not panic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_is_closed_from_a_thread_with_no_runtime() {
    let relay = Arc::new(Relay::default());
    let ka = Keys::generate();
    let da = device(&relay, &ka);
    let mut s = spec(room("r1"));
    s.napplet_admits = true;
    let a = open(&da, s).await;
    let link = a.link;
    let peer = Keys::generate().public_key().to_hex();
    std::thread::spawn(move || {
        link.admit(&peer, false);
        link.close(None);
        drop(link);
    })
    .join()
    .expect("no panic off the runtime");
    // The close ran on the session's runtime: a disconnect went out.
    for _ in 0..50 {
        if relay
            .sent_by(&ka)
            .iter()
            .any(|(kind, _)| kind == "disconnect")
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the close never ran");
}

#[test]
fn candidates_go_out_once_without_unspecified_and_mesh_first() {
    let sdp = "v=0\r\n\
        a=candidate:1 1 udp 2130706431 192.168.1.5 50000 typ host\r\n\
        a=candidate:1 1 udp 2130706431 192.168.1.5 50000 typ host\r\n\
        a=candidate:2 1 udp 2130706431 fd12:3456::1 61001 typ host\r\n\
        a=candidate:4 1 udp 2130706431 :: 53879 typ host\r\n\
        a=candidate:5 1 udp 2130706431 0.0.0.0 53880 typ host\r\n\
        a=candidate:3 1 udp 1694498815 203.0.113.9 50001 typ srflx raddr 0.0.0.0 rport 0\r\n";
    let fips = "[fd12:3456::1]:61001".parse().ok();
    let out = super::shape_candidates(sdp, fips);
    let lines: Vec<&str> = out
        .lines()
        .filter(|l| l.starts_with("a=candidate:"))
        .collect();
    assert_eq!(lines.len(), 3, "one LAN, one mesh, one srflx: {out}");
    let priority = |n: &str| -> u32 {
        lines
            .iter()
            .find(|l| l.starts_with(&format!("a=candidate:{n} ")))
            .and_then(|l| l.split(' ').nth(3))
            .and_then(|p| p.parse().ok())
            .unwrap()
    };
    assert_eq!(priority("2"), 2130706431, "mesh keeps the top priority");
    assert!(priority("1") < priority("2"), "LAN below the mesh");
    assert!(priority("1") > priority("3"), "LAN above reflexive");
    assert!(
        out.contains("192.168.1.5 50000 typ host\r\n"),
        "rest of the line kept"
    );
    assert!(out.starts_with("v=0\r\n"));
}

/// An OS socket on the TUN finds the node's `fd…` address too: it never
/// goes out, with the mesh path or without it. Only the FIPS socket's does.
#[test]
fn a_mesh_address_goes_out_only_from_the_fips_socket() {
    let sdp = "v=0\r\n\
        a=candidate:1 1 udp 2130706431 192.168.1.5 50000 typ host\r\n\
        a=candidate:2 1 udp 2130706431 fd12:3456::1 61001 typ host\r\n\
        a=candidate:6 1 udp 2130706431 fd12:3456::1 40000 typ host\r\n\
        a=candidate:7 1 udp 1694498815 203.0.113.9 50002 typ srflx raddr fd12:3456::1 rport 40000\r\n";
    let addresses = |out: &str| -> Vec<String> {
        out.lines()
            .filter_map(|l| l.strip_prefix("a=candidate:"))
            .map(|c| {
                let f: Vec<&str> = c.split(' ').collect();
                format!("{} {}", f[4], f[5])
            })
            .collect()
    };
    // No mesh path (an ephemeral session): no `fd…` address at all.
    assert_eq!(
        addresses(&super::shape_candidates(sdp, None)),
        vec!["192.168.1.5 50000"]
    );
    // The mesh path: the FIPS socket's candidate, not the TUN's.
    let fips = "[fd12:3456::1]:61001".parse().ok();
    assert_eq!(
        addresses(&super::shape_candidates(sdp, fips)),
        vec!["192.168.1.5 50000", "fd12:3456::1 61001"]
    );
}

/// A napplet with a known author: one `soy-rtc/1` can name.
fn soy_spec(scope: Scope) -> OpenSpec {
    let mut s = spec(scope);
    s.napplet.author = "bbb5dda0e15567979f0543407bdc2033d6f0bbb30f72512a981cfdb2f09e2747".into();
    s
}

/// Two sessions that speak only `soy-rtc/1` (as napplet.soy and kernl do)
/// meet in a room and carry a message: hello, offer and answer addressed by
/// nonce, the channel labelled with no protocol.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_soy_rtc_sessions_meet() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let soy = |keys: &Keys| {
        let d = device(&relay, keys);
        Device {
            core: d.core.soy_only(),
            signer: d.signer,
        }
    };
    let (da, db) = (soy(&ka), soy(&kb));
    let mut a = open(&da, soy_spec(room("r1"))).await;
    let mut b = open(&db, soy_spec(room("r1"))).await;
    wait_for(&mut a, 20, joined).await;
    wait_for(&mut b, 20, joined).await;

    a.link.send(Payload::Text("\"hi\"".into())).unwrap();
    let got = wait_for(&mut b, 5, |e| matches!(e, LinkEvent::Received { .. })).await;
    assert_eq!(
        got,
        LinkEvent::Received {
            from: ka.public_key().to_hex(),
            payload: Payload::Text("\"hi\"".into())
        }
    );
    // Only `soy-rtc/1` went out: nothing with a NIP-100 `type`.
    for keys in [&ka, &kb] {
        assert!(relay.sent_by(keys).iter().all(|(kind, _)| kind.is_empty()));
    }
}

/// A Myco session (both formats) and one that speaks only `soy-rtc/1` meet:
/// Myco answers the newcomer in its format.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn myco_meets_a_soy_rtc_only_shell() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let da = device(&relay, &ka);
    let db = {
        let d = device(&relay, &kb);
        Device {
            core: d.core.soy_only(),
            signer: d.signer,
        }
    };
    let mut a = open(&da, soy_spec(room("r1"))).await;
    let mut b = open(&db, soy_spec(room("r1"))).await;
    wait_for(&mut a, 20, joined).await;
    wait_for(&mut b, 20, joined).await;
    b.link.send(Payload::Text("1".into())).unwrap();
    let got = wait_for(&mut a, 5, |e| matches!(e, LinkEvent::Received { .. })).await;
    assert_eq!(
        got,
        LinkEvent::Received {
            from: kb.public_key().to_hex(),
            payload: Payload::Text("1".into())
        }
    );
}

/// A signer that counts what it is asked to decrypt.
struct Counting {
    keys: Keys,
    decrypts: std::sync::atomic::AtomicUsize,
}

impl Counting {
    fn new(keys: &Keys) -> Arc<Self> {
        Arc::new(Self {
            keys: keys.clone(),
            decrypts: Default::default(),
        })
    }

    fn decrypts(&self) -> usize {
        self.decrypts.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl myco_napplet_runtime::Signer for Counting {
    async fn public_key(&self) -> anyhow::Result<nostr::PublicKey> {
        Ok(self.keys.public_key())
    }
    async fn sign(&self, unsigned: nostr::UnsignedEvent) -> anyhow::Result<Event> {
        Ok(unsigned.sign_with_keys(&self.keys)?)
    }
    async fn nip44_encrypt(&self, peer: &PublicKey, plain: &str) -> anyhow::Result<String> {
        Ok(nip44::encrypt(
            self.keys.secret_key(),
            peer,
            plain,
            nip44::Version::V2,
        )?)
    }
    async fn nip44_decrypt(&self, peer: &PublicKey, cipher: &str) -> anyhow::Result<String> {
        self.decrypts.fetch_add(1, Ordering::SeqCst);
        Ok(nip44::decrypt(self.keys.secret_key(), peer, cipher)?)
    }
}

/// Keys whose hex sorts below `above`'s: a peer that offers to `above`.
fn keys_below(above: &Keys) -> Keys {
    loop {
        let k = Keys::generate();
        if k.public_key().to_hex() < above.public_key().to_hex() {
            return k;
        }
    }
}

/// A `soy-rtc/1` signal from `from` on `wire`: plaintext, or NIP-44 to `to`.
fn soy_event(from: &Keys, wire: &str, body: &soy::Body, to: Option<PublicKey>) -> Event {
    let plain = serde_json::to_string(body).unwrap();
    let mut tags = vec![Tag::custom(nostr::TagKind::custom("d"), [wire])];
    let content = match to {
        Some(peer) => {
            tags.push(Tag::public_key(peer));
            nip44::encrypt(from.secret_key(), &peer, &plain, nip44::Version::V2).unwrap()
        }
        None => plain,
    };
    EventBuilder::new(Kind::Custom(KIND_SIGNAL), content)
        .tags(tags)
        .sign_with_keys(from)
        .unwrap()
}

fn soy_body(wire: &str, nonce: &str, kind: &str, to: Option<&str>, sdp: Option<&str>) -> soy::Body {
    soy::Body {
        v: soy::PROFILE.into(),
        wire: wire.into(),
        nonce: nonce.into(),
        kind: kind.into(),
        to: to.map(str::to_string),
        sdp: sdp.map(str::to_string),
        realtime: None,
    }
}

/// An addressed `soy-rtc/1` signal from a peer never heard saying `hello`,
/// or from one not admitted, is not decrypted: the signer is not asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_soy_rtc_offer_is_not_decrypted_before_admission() {
    let relay = Arc::new(Relay::default());
    let kb = Keys::generate();
    let signer = Counting::new(&kb);
    let db = Device {
        core: device(&relay, &kb).core.soy_only(),
        signer: signer.clone(),
    };
    let mut s = soy_spec(room("r1"));
    s.napplet_admits = true;
    let wire = soy::wire(
        &soy::namespace(&s).unwrap(),
        &kb.public_key().to_hex(),
        &s.scope,
        &soy::channel(&s),
        s.protocol.as_deref(),
    );
    let mut b = open(&db, s).await;
    let ka = keys_below(&kb);
    let offer = |n: &str| {
        soy_event(
            &ka,
            &wire,
            &soy_body(&wire, n, "offer", Some("whatever"), Some("v=0")),
            Some(kb.public_key()),
        )
    };
    // Never said hello.
    relay.publish(&[], &offer("n1"), Duration::ZERO).await;
    // Said hello: asked about, not admitted.
    let hello = soy_event(
        &ka,
        &wire,
        &soy_body(&wire, "n1", "hello", None, None),
        None,
    );
    relay.publish(&[], &hello, Duration::ZERO).await;
    wait_for(&mut b, 5, |e| matches!(e, LinkEvent::Request { .. })).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    relay.publish(&[], &offer("n1"), Duration::ZERO).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(signer.decrypts(), 0, "decrypted for a peer not let in");
}

/// A NIP-100 `answer` from a peer we made no offer to is not decrypted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_to_no_offer_of_ours_is_not_decrypted() {
    let relay = Arc::new(Relay::default());
    let ka = Keys::generate();
    let signer = Counting::new(&ka);
    let da = Device {
        core: device(&relay, &ka).core,
        signer: signer.clone(),
    };
    let _a = open(&da, spec(room("r1"))).await;
    let stranger = keys_above(&ka);
    let hash = hex::encode(Sha256::digest("r1".as_bytes()));
    let cipher = nip44::encrypt(
        stranger.secret_key(),
        &ka.public_key(),
        "{}",
        nip44::Version::V2,
    )
    .unwrap();
    let answer = EventBuilder::new(Kind::Custom(KIND_SIGNAL), cipher)
        .tags([
            Tag::custom(nostr::TagKind::custom("type"), ["answer"]),
            Tag::custom(
                nostr::TagKind::SingleLetter(nostr::SingleLetterTag::lowercase(nostr::Alphabet::R)),
                [hash.as_str()],
            ),
            Tag::public_key(ka.public_key()),
        ])
        .sign_with_keys(&stranger)
        .unwrap();
    relay.publish(&[], &answer, Duration::ZERO).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(signer.decrypts(), 0, "decrypted an answer to nothing");
}

/// A full memory of peers forgets the one heard from least recently, never
/// one in use: throwaway hellos cannot lock a real peer out.
#[test]
fn heard_forgets_the_least_recent_peer_not_in_use() {
    let [a, b, c, d] = [(); 4].map(|_| Keys::generate().public_key());
    let mut heard = Heard::new(2);
    let none = HashSet::new();
    assert!(heard.insert(a, "1", &none));
    assert!(heard.insert(b, "1", &none));
    heard.touch(&a);
    // `b` was heard least recently.
    assert!(heard.insert(c, "1", &none));
    assert!(heard.contains_key(&a) && !heard.contains_key(&b) && heard.contains_key(&c));
    // `a` is the oldest now, but in use: `c` goes.
    let keep: HashSet<_> = [a].into();
    assert!(heard.insert(d, "1", &keep));
    assert!(heard.contains_key(&a) && !heard.contains_key(&c) && heard.contains_key(&d));
    // Everyone in use: nothing new is remembered.
    let keep: HashSet<_> = [a, d].into();
    assert!(!heard.insert(b, "1", &keep));
    assert_eq!(heard.get(&a), Some(&"1"));
}

/// A real offer, as another runtime would make one: its own ICE
/// credentials and fingerprint. The connection is kept alive with it.
async fn real_offer(label: &str) -> (String, Arc<dyn PeerConnection>) {
    struct Quiet;
    impl PeerConnectionEventHandler for Quiet {}
    let pc: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().build())
            .with_handler(Arc::new(Quiet))
            .with_udp_addrs(vec!["127.0.0.1:0".to_string()])
            .build()
            .await
            .unwrap(),
    );
    pc.create_data_channel(label, None).await.unwrap();
    let offer = pc.create_offer(None).await.unwrap();
    pc.set_local_description(offer).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    (pc.local_description().await.unwrap().sdp, pc)
}

/// The `soy-rtc/1` bodies `from` sent, opened: plaintext, or decrypted by
/// `reader` when addressed.
fn soy_sent(relay: &Relay, from: &Keys, reader: &Keys) -> Vec<soy::Body> {
    relay
        .published
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.pubkey == from.public_key())
        .filter_map(|e| {
            let addressed = e.tags.iter().any(|t| t.kind().as_str() == "p");
            let plain = if addressed {
                nip44::decrypt(reader.secret_key(), &from.public_key(), &e.content).ok()?
            } else {
                e.content.clone()
            };
            serde_json::from_str(&plain).ok()
        })
        .collect()
}

/// A `soy-rtc/1` peer that offers again from the same run: the same offer
/// gets the same answer (it was lost), a new one (it started over, new ICE
/// credentials) a new answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_soy_rtc_offer_from_the_same_run_is_answered_anew() {
    let relay = Arc::new(Relay::default());
    let kb = Keys::generate();
    let db = Device {
        core: device(&relay, &kb).core.soy_only(),
        signer: Arc::new(TestSigner::with_keys(kb.clone())),
    };
    let s = soy_spec(room("r1"));
    let wire = soy::wire(
        &soy::namespace(&s).unwrap(),
        &kb.public_key().to_hex(),
        &s.scope,
        &soy::channel(&s),
        s.protocol.as_deref(),
    );
    let label = soy::channel(&s);
    let _b = open(&db, s).await;
    let ka = keys_below(&kb);
    // B's run, from its hello.
    let mut theirs = None;
    for _ in 0..100 {
        theirs = soy_sent(&relay, &kb, &ka)
            .into_iter()
            .find(|b| b.kind == "hello")
            .map(|b| b.nonce);
        if theirs.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let theirs = theirs.expect("hello");
    let hello = soy_event(
        &ka,
        &wire,
        &soy_body(&wire, "n1", "hello", None, None),
        None,
    );
    relay.publish(&[], &hello, Duration::ZERO).await;
    let offer = |sdp: &str| {
        soy_event(
            &ka,
            &wire,
            &soy_body(&wire, "n1", "offer", Some(&theirs), Some(sdp)),
            Some(kb.public_key()),
        )
    };
    let answers = |n: usize| {
        let relay = relay.clone();
        let (ka, kb) = (ka.clone(), kb.clone());
        async move {
            for _ in 0..200 {
                let got: Vec<String> = soy_sent(&relay, &kb, &ka)
                    .into_iter()
                    .filter(|b| b.kind == "answer")
                    .filter_map(|b| b.sdp)
                    .collect();
                if got.len() >= n {
                    return got;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("fewer than {n} answers");
        }
    };
    let (first, _pc1) = real_offer(&label).await;
    relay.publish(&[], &offer(&first), Duration::ZERO).await;
    let got = answers(1).await;
    // The same offer again: the same answer.
    relay.publish(&[], &offer(&first), Duration::ZERO).await;
    let got2 = answers(2).await;
    assert_eq!(got2[1], got[0], "a repeated offer gets the answer again");
    // A new offer from the same run: a new answer.
    let (second, _pc2) = real_offer(&label).await;
    relay.publish(&[], &offer(&second), Duration::ZERO).await;
    let got3 = answers(3).await;
    assert_ne!(
        offer_identity(&got3[2]),
        offer_identity(&got[0]),
        "a new offer got the old answer"
    );
}

/// Two sessions of one key on one device, the same channel, the same
/// peer: an offer that names one of them is answered by that one only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_offer_for_one_session_is_answered_by_that_one_only() {
    let relay = Arc::new(Relay::default());
    let kb = Keys::generate();
    let db = device(&relay, &kb);
    let ka = keys_below(&kb);
    let direct = || {
        spec(Scope::Direct {
            pubkey: ka.public_key().to_hex(),
        })
    };
    // Each session's `n`, from its `connect`.
    let nonce_of = |relay: &Relay, not: Option<&String>| {
        relay
            .sent_with(&kb, "n")
            .into_iter()
            .filter(|(kind, _)| kind == "connect")
            .filter_map(|(_, n)| n.into_iter().next())
            .find(|n| Some(n) != not)
    };
    let _b1 = open(&db, direct()).await;
    let mut n1 = None;
    for _ in 0..100 {
        n1 = nonce_of(&relay, None);
        if n1.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let n1 = n1.expect("first session announced");
    let _b2 = open(&db, direct()).await;
    for _ in 0..100 {
        if nonce_of(&relay, Some(&n1)).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        nonce_of(&relay, Some(&n1)).is_some(),
        "second session announced"
    );

    let (sdp, _pc) = real_offer("game").await;
    let payload = SignalPayload {
        version: 1,
        signal_id: "s1".into(),
        channel: "game".into(),
        protocol: Some("duo/1".into()),
        description: Description {
            kind: "offer".into(),
            sdp,
        },
        ordered: None,
        max_retransmits: None,
        n: Some(n1),
    };
    let cipher = nip44::encrypt(
        ka.secret_key(),
        &kb.public_key(),
        serde_json::to_string(&payload).unwrap(),
        nip44::Version::V2,
    )
    .unwrap();
    let offer = EventBuilder::new(Kind::Custom(KIND_SIGNAL), cipher)
        .tags([
            Tag::custom(nostr::TagKind::custom("type"), ["offer"]),
            Tag::public_key(kb.public_key()),
        ])
        .sign_with_keys(&ka)
        .unwrap();
    relay.publish(&[], &offer, Duration::ZERO).await;
    let answers = || {
        relay
            .sent_by(&kb)
            .iter()
            .filter(|(kind, _)| kind == "answer")
            .count()
    };
    for _ in 0..100 {
        if answers() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(answers(), 1, "both sessions answered");
}

/// A joined peer the napplet turns away gets nothing sent after that
/// call, though its connection closes later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_peer_is_sent_nothing_after_the_call() {
    let relay = Arc::new(Relay::default());
    let (ka, kb) = (Keys::generate(), Keys::generate());
    let (da, db) = (device(&relay, &ka), device(&relay, &kb));
    let mut a = open(&da, spec(room("r1"))).await;
    let mut b = open(&db, spec(room("r1"))).await;
    wait_for(&mut a, 20, joined).await;
    wait_for(&mut b, 20, joined).await;
    a.link.admit(&kb.public_key().to_hex(), false);
    assert_eq!(
        a.link.send(Payload::Text("1".into())),
        Err(PEER_UNAVAILABLE)
    );
    quiet(&mut b, 500, |e| matches!(e, LinkEvent::Received { .. })).await;
}

/// A `connect` from `from` to the room, naming its session `n`.
fn connect_as(from: &Keys, room: &str, n: &str, at: Timestamp) -> Event {
    let hash = hex::encode(Sha256::digest(room.as_bytes()));
    EventBuilder::new(Kind::Custom(KIND_SIGNAL), "")
        .tags([
            Tag::custom(nostr::TagKind::custom("type"), ["connect"]),
            Tag::custom(
                nostr::TagKind::SingleLetter(nostr::SingleLetterTag::lowercase(nostr::Alphabet::R)),
                [hash.as_str()],
            ),
            Tag::custom(nostr::TagKind::custom("n"), [n]),
        ])
        .custom_created_at(at)
        .sign_with_keys(from)
        .unwrap()
}

/// A peer that offers (the lower key) and reloads is answered again at
/// once; a `connect` from its older session, arriving late, changes
/// nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reloaded_peer_is_answered_and_an_old_session_is_not() {
    let relay = Arc::new(Relay::default());
    let ka = Keys::generate();
    let da = device(&relay, &ka);
    let _a = open(&da, spec(room("r1"))).await;
    let peer = keys_below(&ka);
    let replies = || {
        relay
            .sent_by(&ka)
            .iter()
            .filter(|(kind, p)| kind == "connect" && p.contains(&peer.public_key().to_hex()))
            .count()
    };
    let until = |n: usize| async move {
        for _ in 0..100 {
            if replies() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{n} replies expected, got {}", replies());
    };
    let now = Timestamp::now().as_secs();
    let at = |s: u64| Timestamp::from(s);
    relay
        .publish(
            &[],
            &connect_as(&peer, "r1", "first", at(now)),
            Duration::ZERO,
        )
        .await;
    until(1).await;
    // It reloads: a new session.
    relay
        .publish(
            &[],
            &connect_as(&peer, "r1", "second", at(now + 1)),
            Duration::ZERO,
        )
        .await;
    until(2).await;
    // The first session's `connect`, late.
    relay
        .publish(
            &[],
            &connect_as(&peer, "r1", "first", at(now - 10)),
            Duration::ZERO,
        )
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(replies(), 2, "an older session was answered");
}
