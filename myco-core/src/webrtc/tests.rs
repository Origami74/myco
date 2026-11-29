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

impl Relay {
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

fn device(relay: &Arc<Relay>, keys: &Keys) -> CoreWebrtc {
    CoreWebrtc::new(
        relay.clone(),
        Arc::new(TestSigner::with_keys(keys.clone())),
        None,
        vec!["wss://relay.test".into()],
        Vec::new(),
    )
    // Loopback only: a test must not depend on this machine's network.
    .bound_to(&["127.0.0.1:0"])
}

fn spec(scope: Scope) -> OpenSpec {
    OpenSpec {
        napplet: NappletIdentity::new("duo", "hash"),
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

async fn open(device: &CoreWebrtc, spec: OpenSpec) -> Opened {
    let (tx, rx) = mpsc::unbounded_channel();
    let opened = device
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
async fn a_refused_peer_is_sent_nothing() {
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
    quiet(&mut guest, 3000, joined).await;
    quiet(&mut host, 100, joined).await;
    for (kind, p) in relay.sent_by(&kh) {
        assert!(
            kind == "connect" && !p.contains(&to_guest),
            "host sent {kind}"
        );
    }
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
    let d = CoreWebrtc::new(
        relay,
        Arc::new(myco_napplet_runtime::testing::AbsentSigner),
        None,
        vec!["wss://relay.test".into()],
        Vec::new(),
    );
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
        myco_ping: false,
    };
    // Without the ping flag, byte for byte what paja sends.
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
    let mesh_only = |keys: &Keys, stack: fips_host::netstack::Netstack| {
        device(&relay, keys)
            .bound_to(&[])
            .with_mesh(Arc::new(move || Some(stack.clone())))
    };
    let (da, db) = (mesh_only(&ka, ma), mesh_only(&kb, mb));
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
    let out = super::shape_candidates(sdp);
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
