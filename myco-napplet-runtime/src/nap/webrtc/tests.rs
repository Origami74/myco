//! NAP-WEBRTC's napplet-facing half, over the loopback transport and a
//! scripted one.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::loopback::LoopbackNet;
use super::*;
use crate::dispatch::{dispatch, NapContext, Outcome};
use crate::seams::Envelope;
use crate::session::{NappletIdentity, Session, Streamer, IMPLEMENTED_DOMAINS};
use crate::testing::test_context;

const ALICE: &str = "aa00000000000000000000000000000000000000000000000000000000000001";
const BOB: &str = "bb00000000000000000000000000000000000000000000000000000000000002";
const CAROL: &str = "cc00000000000000000000000000000000000000000000000000000000000003";

fn ctx_with(transport: Arc<dyn WebrtcTransport>) -> NapContext {
    let (mut ctx, _signer) = test_context();
    ctx.webrtc = Arc::new(Webrtc::new(transport));
    ctx
}

type Pushed = Arc<Mutex<Vec<Value>>>;

/// An established window offering and granted `webrtc` (and `grants`).
fn window_with(grants: &[&str]) -> (Session, Pushed) {
    let pushed: Pushed = Arc::new(Mutex::new(Vec::new()));
    let sink = pushed.clone();
    let implemented = IMPLEMENTED_DOMAINS.iter().copied().chain(["webrtc"]);
    let granted = grants.iter().copied().chain(["webrtc"]);
    let mut s =
        Session::with_implemented(NappletIdentity::new("duo", "hash"), granted, implemented)
            .with_streamer(Streamer {
                push: Arc::new(move |e| {
                    sink.lock().unwrap().push(serde_json::to_value(&e).unwrap())
                }),
                spawn: Arc::new(|work| {
                    tokio::spawn(work);
                }),
            });
    s.on_ready();
    (s, pushed)
}

fn window() -> (Session, Pushed) {
    window_with(&[])
}

/// What a call answered: its reply, or (for `open`) the result it pushed.
async fn call(ctx: &NapContext, s: &mut Session, pushed: &Pushed, e: Envelope) -> Value {
    let before = pushed.lock().unwrap().len();
    match dispatch(ctx, s, &e).await {
        Outcome::Reply(r) if !r.is_empty() => serde_json::to_value(&r[0]).unwrap(),
        Outcome::Reply(_) => pushed.lock().unwrap()[before].clone(),
        other => panic!("no reply: {other:?}"),
    }
}

fn open_req(id: &str, request: Value) -> Envelope {
    Envelope::new("webrtc.open")
        .with_id(id)
        .with_field("request", request)
}

fn room(room: &str) -> Value {
    json!({ "scope": { "type": "room", "room": room }, "channel": "game" })
}

/// Open and return the session id, panicking on an error.
async fn open_ok(ctx: &NapContext, s: &mut Session, p: &Pushed, request: Value) -> String {
    let r = call(ctx, s, p, open_req("o", request)).await;
    assert_eq!(r["type"], "webrtc.open.result", "{r}");
    assert!(r.get("error").is_none(), "{r}");
    r["session"]["id"].as_str().unwrap().to_string()
}

/// The `webrtc.event` payloads pushed so far.
fn events(p: &Pushed) -> Vec<Value> {
    p.lock()
        .unwrap()
        .iter()
        .filter(|f| f["type"] == "webrtc.event")
        .map(|f| f["event"].clone())
        .collect()
}

fn events_of(p: &Pushed, kind: &str) -> Vec<Value> {
    events(p)
        .into_iter()
        .filter(|e| e["type"] == kind)
        .collect()
}

fn send(sid: &str, payload: Value) -> Envelope {
    Envelope::new("webrtc.send")
        .with_id("s")
        .with_field("sessionId", sid)
        .with_field("payload", payload)
}

fn send_bytes(sid: &str, b64: &str) -> Envelope {
    Envelope::new("webrtc.sendBytes")
        .with_id("b")
        .with_field("sessionId", sid)
        .with_field("bytes", b64)
}

fn admit(sid: &str, pubkey: &str, accept: bool) -> Envelope {
    Envelope::new("webrtc.admit")
        .with_id("a")
        .with_field("sessionId", sid)
        .with_field("pubkey", pubkey)
        .with_field("accept", accept)
}

/// Two devices on one loopback net.
fn two() -> (NapContext, NapContext) {
    let net = LoopbackNet::new();
    (ctx_with(net.transport(ALICE)), ctx_with(net.transport(BOB)))
}

#[tokio::test]
async fn two_devices_in_a_room_join_and_exchange_payloads() {
    let (ca, cb) = two();
    let (mut sa, pa) = window();
    let (mut sb, pb) = window();
    let ida = open_ok(&ca, &mut sa, &pa, room("r1")).await;
    let idb = open_ok(&cb, &mut sb, &pb, room("r1")).await;

    let joined = events_of(&pa, "peer");
    assert_eq!(joined.len(), 1);
    assert_eq!(joined[0]["pubkey"], BOB);
    assert_eq!(joined[0]["state"], "joined");
    assert_eq!(joined[0]["sessionId"], ida.as_str());
    assert_eq!(events_of(&pa, "state")[0]["state"], "open");
    assert_eq!(events_of(&pb, "peer")[0]["pubkey"], ALICE);

    let r = call(&ca, &mut sa, &pa, send(&ida, json!({ "jump": true }))).await;
    assert_eq!(r, json!({ "type": "webrtc.send.result", "id": "s" }));
    let got = events_of(&pb, "message");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["from"], ALICE);
    assert_eq!(got[0]["payload"], json!({ "jump": true }));
    assert_eq!(got[0]["sessionId"], idb.as_str());

    // Bytes travel as bytes and arrive as a `bytes` event, never `message`.
    let r = call(&cb, &mut sb, &pb, send_bytes(&idb, "AAEC/w==")).await;
    assert!(r.get("error").is_none(), "{r}");
    let got = events_of(&pa, "bytes");
    assert_eq!(got[0]["bytes"], "AAEC/w==");
    assert_eq!(got[0]["from"], BOB);
    assert!(events_of(&pa, "message").is_empty());
}

#[tokio::test]
async fn the_open_result_comes_before_any_event_of_its_session() {
    let (ca, cb) = two();
    let (mut sa, pa) = window();
    let (mut sb, pb) = window();
    open_ok(&ca, &mut sa, &pa, room("r1")).await;
    // Bob's peer joins inside his `open`: held until his result is out.
    open_ok(&cb, &mut sb, &pb, room("r1")).await;
    let frames = pb.lock().unwrap().clone();
    assert_eq!(frames[0]["type"], "webrtc.open.result");
    assert_eq!(frames[1]["event"]["type"], "peer");
    // And the result already says the session is open.
    assert_eq!(frames[0]["session"]["state"], "open");
}

#[tokio::test]
async fn the_result_reports_what_was_established() {
    let (ca, _) = two();
    let (mut sa, pa) = window();
    let r = call(
        &ca,
        &mut sa,
        &pa,
        open_req(
            "o",
            json!({
                "scope": { "type": "room", "room": "r1" },
                "ordered": false, "maxRetransmits": 0, "protocol": "duo/1",
                "identity": "ephemeral",
                "signaling": { "relays": ["wss://relay.example.com", "http://nope", "wss://relay.example.com"] }
            }),
        ),
    )
    .await;
    let session = &r["session"];
    assert_eq!(session["channel"], "default");
    assert_eq!(session["protocol"], "duo/1");
    assert_eq!(session["ordered"], false);
    assert_eq!(session["maxRetransmits"], 0);
    assert_eq!(session["maxPayloadBytes"], MAX_PAYLOAD_BYTES);
    assert_eq!(session["identity"], "ephemeral");
    assert_eq!(session["state"], "connecting");
    // A relay the runtime would not dial is left out, and duplicates once.
    assert_eq!(
        session["signaling"],
        json!({ "relays": ["wss://relay.example.com"] })
    );
}

#[tokio::test]
async fn different_channels_or_semantics_do_not_meet() {
    let (ca, cb) = two();
    let (mut sa, pa) = window();
    let (mut sb, pb) = window();
    open_ok(&ca, &mut sa, &pa, room("r1")).await;
    open_ok(
        &cb,
        &mut sb,
        &pb,
        json!({ "scope": { "type": "room", "room": "r1" }, "channel": "game", "ordered": false }),
    )
    .await;
    assert!(events(&pa).is_empty());
    assert!(events(&pb).is_empty());
}

#[tokio::test]
async fn admission_holds_a_peer_until_the_napplet_says_yes() {
    let (ca, cb) = two();
    let (mut host, ph) = window();
    let (mut guest, pg) = window_with(&["identity"]);
    let mut req = room("game-1");
    req["admission"] = json!("napplet");
    let hid = open_ok(&ca, &mut host, &ph, req).await;
    let gid = open_ok(&cb, &mut guest, &pg, room("game-1")).await;

    let requests = events_of(&ph, "request");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["pubkey"], BOB);
    assert_eq!(requests[0]["identity"], "account");
    // Nothing reached the guest yet, and nobody has joined.
    assert!(events(&pg).is_empty());
    assert!(events_of(&ph, "peer").is_empty());
    let r = call(&cb, &mut guest, &pg, send(&gid, json!(1))).await;
    assert_eq!(r["error"], PEER_UNAVAILABLE);

    let r = call(&ca, &mut host, &ph, admit(&hid, BOB, true)).await;
    assert_eq!(r, json!({ "type": "webrtc.admit.result", "id": "a" }));
    assert_eq!(events_of(&ph, "peer")[0]["pubkey"], BOB);
    assert_eq!(events_of(&pg, "peer")[0]["pubkey"], ALICE);

    // Admitted once: a second answer is for nobody.
    let r = call(&ca, &mut host, &ph, admit(&hid, BOB, true)).await;
    assert_eq!(r["error"], PEER_UNAVAILABLE);
}

#[tokio::test]
async fn a_refused_peer_learns_only_that_it_was_rejected() {
    let (ca, cb) = two();
    let (mut host, ph) = window();
    let (mut guest, pg) = window();
    let mut req = room("game-1");
    req["admission"] = json!("napplet");
    let hid = open_ok(&ca, &mut host, &ph, req).await;
    open_ok(&cb, &mut guest, &pg, room("game-1")).await;

    call(&ca, &mut host, &ph, admit(&hid, BOB, false)).await;
    let failed = events_of(&pg, "peer");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["pubkey"], ALICE);
    assert_eq!(failed[0]["state"], "failed");
    assert_eq!(failed[0]["reason"], "rejected");
    assert!(events_of(&ph, "peer").is_empty());
}

#[tokio::test]
async fn a_direct_session_meets_only_the_peer_it_names() {
    let net = LoopbackNet::new();
    let ca = ctx_with(net.transport(ALICE));
    let cb = ctx_with(net.transport(BOB));
    let cc = ctx_with(net.transport(CAROL));
    let (mut sa, pa) = window();
    let (mut sb, pb) = window();
    let (mut sc, pc) = window();
    let direct =
        |to: &str| json!({ "scope": { "type": "direct", "pubkey": to }, "channel": "game" });
    open_ok(&ca, &mut sa, &pa, direct(BOB)).await;
    open_ok(&cc, &mut sc, &pc, direct(ALICE)).await;
    assert!(events(&pa).is_empty(), "Carol is not who Alice called");
    open_ok(&cb, &mut sb, &pb, direct(ALICE)).await;
    assert_eq!(events_of(&pa, "peer")[0]["pubkey"], BOB);
    assert!(events(&pc).is_empty());
}

#[tokio::test]
async fn a_rooms_peer_list_keeps_others_out() {
    let net = LoopbackNet::new();
    let ca = ctx_with(net.transport(ALICE));
    let cb = ctx_with(net.transport(BOB));
    let cc = ctx_with(net.transport(CAROL));
    let (mut sa, pa) = window();
    let (mut sb, _pb) = window();
    let (mut sc, pc) = window();
    open_ok(
        &ca,
        &mut sa,
        &pa,
        json!({ "scope": { "type": "room", "room": "r", "peers": [BOB] }, "channel": "game" }),
    )
    .await;
    open_ok(&cc, &mut sc, &pc, room("r")).await;
    open_ok(&cb, &mut sb, &_pb, room("r")).await;
    let peers: Vec<_> = events_of(&pa, "peer")
        .iter()
        .map(|e| e["pubkey"].clone())
        .collect();
    assert_eq!(peers, vec![json!(BOB)]);
    // Carol and Bob still meet each other.
    assert_eq!(events_of(&pc, "peer")[0]["pubkey"], BOB);
}

#[tokio::test]
async fn closing_tells_the_peer_and_forgets_the_session() {
    let (ca, cb) = two();
    let (mut sa, pa) = window();
    let (mut sb, pb) = window();
    let ida = open_ok(&ca, &mut sa, &pa, room("r1")).await;
    open_ok(&cb, &mut sb, &pb, room("r1")).await;

    let close = Envelope::new("webrtc.close")
        .with_id("c")
        .with_field("sessionId", ida.as_str())
        .with_field("reason", "bye");
    let r = call(&ca, &mut sa, &pa, close.clone()).await;
    assert_eq!(r, json!({ "type": "webrtc.close.result", "id": "c" }));
    let left = events_of(&pb, "peer");
    assert_eq!(left.last().unwrap()["state"], "left");
    assert_eq!(left.last().unwrap()["pubkey"], ALICE);

    let r = call(&ca, &mut sa, &pa, close).await;
    assert_eq!(r["error"], SESSION_NOT_FOUND);
    let r = call(&ca, &mut sa, &pa, send(&ida, json!(1))).await;
    assert_eq!(r["error"], SESSION_NOT_FOUND);
    assert_eq!(ca.webrtc.open_sessions(), 0);
}

#[tokio::test]
async fn a_closing_window_ends_its_sessions() {
    let (ca, cb) = two();
    let (mut sa, pa) = window();
    let (mut sb, pb) = window();
    open_ok(&ca, &mut sa, &pa, room("r1")).await;
    open_ok(&cb, &mut sb, &pb, room("r1")).await;
    drop(sa);
    assert_eq!(ca.webrtc.open_sessions(), 0);
    assert_eq!(events_of(&pb, "peer").last().unwrap()["state"], "left");
}

#[tokio::test]
async fn sessions_belong_to_the_window_that_opened_them() {
    let (ca, _) = two();
    let (mut sa, pa) = window();
    let (mut other, po) = window();
    let ida = open_ok(&ca, &mut sa, &pa, room("r1")).await;
    let r = call(&ca, &mut other, &po, send(&ida, json!(1))).await;
    assert_eq!(r["error"], SESSION_NOT_FOUND);
}

#[tokio::test]
async fn a_window_holds_at_most_four_sessions() {
    let (ca, _) = two();
    let (mut sa, pa) = window();
    for i in 0..MAX_SESSIONS_PER_WINDOW {
        open_ok(&ca, &mut sa, &pa, room(&format!("r{i}"))).await;
    }
    let r = call(&ca, &mut sa, &pa, open_req("o", room("one-more"))).await;
    assert_eq!(r["error"], SESSION_LIMIT);
}

#[tokio::test]
async fn payload_rules() {
    let (ca, cb) = two();
    let (mut sa, pa) = window();
    let (mut sb, pb) = window();
    let ida = open_ok(&ca, &mut sa, &pa, room("r1")).await;

    // Nobody joined yet.
    let r = call(&ca, &mut sa, &pa, send(&ida, json!(1))).await;
    assert_eq!(r["error"], PEER_UNAVAILABLE);
    open_ok(&cb, &mut sb, &pb, room("r1")).await;

    let big = "x".repeat(MAX_PAYLOAD_BYTES);
    let r = call(&ca, &mut sa, &pa, send(&ida, json!(big))).await;
    assert_eq!(r["error"], PAYLOAD_TOO_LARGE, "the JSON quotes count");
    let r = call(
        &ca,
        &mut sa,
        &pa,
        send(&ida, json!("x".repeat(MAX_PAYLOAD_BYTES - 2))),
    )
    .await;
    assert!(r.get("error").is_none(), "exactly the limit: {r}");

    // Bytes: the limit, encoded, goes; one byte more is refused, and so is
    // anything longer, unread, even when it is not base64 at all.
    let b64 = |n: usize| base64::engine::general_purpose::STANDARD.encode(vec![7u8; n]);
    let r = call(&ca, &mut sa, &pa, send_bytes(&ida, &b64(MAX_PAYLOAD_BYTES))).await;
    assert!(r.get("error").is_none(), "{r}");
    let r = call(
        &ca,
        &mut sa,
        &pa,
        send_bytes(&ida, &b64(MAX_PAYLOAD_BYTES + 1)),
    )
    .await;
    assert_eq!(r["error"], PAYLOAD_TOO_LARGE);
    let r = call(
        &ca,
        &mut sa,
        &pa,
        send_bytes(&ida, &"!".repeat(MAX_PAYLOAD_BYTES * 2)),
    )
    .await;
    assert_eq!(r["error"], PAYLOAD_TOO_LARGE);

    for bad in ["AAEC/w", "AAEC/w==\n", "AAEC_w==", "AAEC/x==", "data:,AA=="] {
        let r = call(&ca, &mut sa, &pa, send_bytes(&ida, bad)).await;
        assert_eq!(r["error"], INVALID_REQUEST, "{bad}");
    }
    let r = call(&ca, &mut sa, &pa, send_bytes(&ida, "")).await;
    assert!(r.get("error").is_none(), "empty bytes are bytes");
    assert_eq!(events_of(&pb, "bytes").last().unwrap()["bytes"], "");
}

#[tokio::test]
async fn open_checks_its_request() {
    let (ca, _) = two();
    let (mut sa, pa) = window();
    let cases = [
        (
            json!({ "scope": { "type": "direct", "pubkey": "ABC" } }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "direct", "pubkey": ALICE.to_uppercase() } }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "broadcast" } }),
            UNSUPPORTED_SCOPE,
        ),
        (
            json!({ "scope": { "type": "room", "room": "" } }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "room", "room": "r", "peers": ["x"] } }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "room", "room": "r" }, "ordered": "no" }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "room", "room": "r" }, "maxRetransmits": -1 }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "room", "room": "r" }, "identity": "anon" }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "room", "room": "r" }, "admission": "host" }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "room", "room": "r" }, "signaling": { "neighborhood": "household" } }),
            INVALID_REQUEST,
        ),
        (
            json!({ "scope": { "type": "room", "room": "r" }, "signaling": { "neighborhood": "neighborhood://h1" } }),
            POLICY_DENIED,
        ),
        (json!("room"), INVALID_REQUEST),
    ];
    for (request, want) in cases {
        let r = call(&ca, &mut sa, &pa, open_req("o", request.clone())).await;
        assert_eq!(r["error"], want, "{request}");
    }
    // A room id as long as #149's derived ones is fine.
    open_ok(&ca, &mut sa, &pa, room(&"f".repeat(64))).await;
}

#[tokio::test]
async fn a_neighborhood_is_passed_on_with_the_neighbor_grant() {
    let (ca, _) = two();
    let (mut sa, pa) = window_with(&["neighbor"]);
    let r = call(
        &ca,
        &mut sa,
        &pa,
        open_req(
            "o",
            json!({ "scope": { "type": "room", "room": "r" }, "signaling": { "neighborhood": "neighborhood://h1" } }),
        ),
    )
    .await;
    assert_eq!(
        r["session"]["signaling"],
        json!({ "relays": [], "neighborhood": "neighborhood://h1" })
    );
}

#[tokio::test]
async fn without_a_transport_open_says_signaling_unavailable() {
    let (ctx, _signer) = test_context();
    let (mut s, p) = window();
    let r = call(&ctx, &mut s, &p, open_req("o", room("r"))).await;
    assert_eq!(r["error"], SIGNALING_UNAVAILABLE);
    assert_eq!(ctx.webrtc.open_sessions(), 0);
}

#[tokio::test]
async fn offered_but_refused_without_the_grant() {
    let (ca, _) = two();
    let mut s = Session::new(NappletIdentity::new("duo", "hash"), ["relay"]);
    s.on_ready();
    assert!(IMPLEMENTED_DOMAINS.contains(&"webrtc"));
    let out = dispatch(&ca, &mut s, &open_req("o", room("r"))).await;
    let Outcome::Reply(r) = out else {
        panic!("{out:?}")
    };
    let r = serde_json::to_value(&r[0]).unwrap();
    assert!(r["error"].as_str().unwrap().contains("not granted"), "{r}");
    assert_eq!(ca.webrtc.open_sessions(), 0);
}

/// A transport the test drives by hand: it hands back the events callback
/// and records what the link was asked.
#[derive(Default)]
struct Scripted {
    events: Mutex<Option<LinkEvents>>,
    admitted: Arc<Mutex<Vec<(String, bool)>>>,
    /// The key of the signer each `open` was handed.
    signers: Mutex<Vec<Option<nostr::PublicKey>>>,
    /// The `identity` each `open` asked the transport for.
    identities: Mutex<Vec<Option<IdentityMode>>>,
}

struct ScriptedLink(Arc<Mutex<Vec<(String, bool)>>>);

impl WebrtcLink for ScriptedLink {
    fn send(&self, _: Payload) -> Result<(), &'static str> {
        Ok(())
    }
    fn admit(&self, pubkey: &str, accept: bool) {
        self.0.lock().unwrap().push((pubkey.to_string(), accept));
    }
    fn close(&self, _: Option<&str>) {}
}

#[async_trait]
impl WebrtcTransport for Scripted {
    async fn open(&self, spec: OpenSpec, events: LinkEvents) -> Result<Opened, &'static str> {
        let key = spec.signer.public_key().await.ok();
        self.signers.lock().unwrap().push(key);
        self.identities.lock().unwrap().push(spec.identity);
        *self.events.lock().unwrap() = Some(events);
        Ok(Opened {
            link: Box::new(ScriptedLink(self.admitted.clone())),
            ordered: spec.ordered,
            max_retransmits: spec.max_retransmits,
            signaling: spec.signaling,
            identity: None,
        })
    }
}

impl Scripted {
    fn emit(&self, event: LinkEvent) {
        let events = self.events.lock().unwrap().clone().unwrap();
        events(event);
    }
}

async fn scripted(request: Value) -> (Arc<Scripted>, NapContext, Session, Pushed, String) {
    let t = Arc::new(Scripted::default());
    let ctx = ctx_with(t.clone());
    let (mut s, p) = window();
    let id = open_ok(&ctx, &mut s, &p, request).await;
    (t, ctx, s, p, id)
}

fn joined(pubkey: &str) -> LinkEvent {
    LinkEvent::Joined {
        pubkey: pubkey.into(),
        identity: None,
    }
}

#[tokio::test]
async fn payloads_from_anyone_but_a_joined_peer_are_dropped() {
    let (t, _ctx, _s, p, _id) = scripted(room("r")).await;
    t.emit(LinkEvent::Received {
        from: BOB.into(),
        payload: Payload::Text("1".into()),
    });
    assert!(events_of(&p, "message").is_empty());
    t.emit(joined(BOB));
    t.emit(LinkEvent::Received {
        from: BOB.into(),
        payload: Payload::Text("not json".into()),
    });
    assert!(events_of(&p, "message").is_empty(), "not a JSON payload");
    t.emit(LinkEvent::Received {
        from: BOB.into(),
        payload: Payload::Text("[1,2]".into()),
    });
    assert_eq!(events_of(&p, "message")[0]["payload"], json!([1, 2]));
}

#[tokio::test]
async fn a_peer_the_scope_does_not_allow_is_turned_away() {
    let (t, _ctx, _s, p, _id) =
        scripted(json!({ "scope": { "type": "direct", "pubkey": BOB } })).await;
    t.emit(joined(CAROL));
    assert!(events(&p).is_empty());
    assert_eq!(
        *t.admitted.lock().unwrap(),
        vec![(CAROL.to_string(), false)]
    );
}

#[tokio::test]
async fn at_most_eight_peers_join() {
    let (t, _ctx, _s, p, _id) = scripted(room("r")).await;
    for i in 0..=MAX_PEERS {
        t.emit(joined(&format!("{i:064x}")));
    }
    assert_eq!(events_of(&p, "peer").len(), MAX_PEERS);
    assert_eq!(t.admitted.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stats_are_rounded_rate_limited_and_say_no_more() {
    let (t, _ctx, _s, p, _id) = scripted(room("r")).await;
    t.emit(joined(BOB));
    let stats = || LinkEvent::Stats {
        pubkey: BOB.into(),
        rtt_ms: Some(41.7),
        loss_ratio: Some(1.5),
    };
    t.emit(stats());
    t.emit(stats());
    let got = events_of(&p, "stats");
    assert_eq!(got.len(), 1, "at most once a second per peer");
    assert_eq!(
        got[0],
        json!({ "type": "stats", "sessionId": got[0]["sessionId"], "pubkey": BOB, "rttMs": 42.0, "lossRatio": 1.0 })
    );
    // Unknown peers report nothing.
    t.emit(LinkEvent::Stats {
        pubkey: CAROL.into(),
        rtt_ms: Some(1.0),
        loss_ratio: None,
    });
    assert_eq!(events_of(&p, "stats").len(), 1);
}

#[tokio::test]
async fn a_direct_sessions_stats_name_no_peer() {
    let (t, _ctx, _s, p, _id) =
        scripted(json!({ "scope": { "type": "direct", "pubkey": BOB } })).await;
    t.emit(joined(BOB));
    t.emit(LinkEvent::Stats {
        pubkey: BOB.into(),
        rtt_ms: Some(10.0),
        loss_ratio: None,
    });
    assert!(events_of(&p, "stats")[0].get("pubkey").is_none());
}

#[tokio::test]
async fn a_transport_closing_the_session_says_why_and_ends_it() {
    let (t, ctx, mut s, p, id) = scripted(room("r")).await;
    t.emit(joined(BOB));
    t.emit(LinkEvent::Closed {
        reason: Some("ice failed".into()),
    });
    let closed = events_of(&p, "closed");
    assert_eq!(
        closed[0],
        json!({ "type": "closed", "sessionId": id.as_str(), "reason": "ice failed" })
    );
    assert_eq!(events_of(&p, "state").last().unwrap()["state"], "closed");
    let r = call(&ctx, &mut s, &p, send(&id, json!(1))).await;
    assert_eq!(r["error"], SESSION_NOT_FOUND);
    // Nothing after the end.
    t.emit(joined(CAROL));
    assert_eq!(events_of(&p, "peer").len(), 1);
}

fn request(pubkey: &str) -> LinkEvent {
    LinkEvent::Request {
        pubkey: pubkey.into(),
        identity: None,
    }
}

fn admitting() -> Value {
    json!({ "scope": { "type": "room", "room": "r" }, "admission": "napplet" })
}

#[tokio::test]
async fn under_admission_only_a_peer_the_napplet_let_in_joins() {
    let (t, ctx, mut s, p, id) = scripted(admitting()).await;
    // Never asked about: turned away, unseen, whatever the transport says.
    t.emit(joined(BOB));
    assert!(events_of(&p, "peer").is_empty());
    assert_eq!(*t.admitted.lock().unwrap(), vec![(BOB.to_string(), false)]);

    t.emit(request(BOB));
    let r = call(&ctx, &mut s, &p, admit(&id, BOB, true)).await;
    assert!(r.get("error").is_none(), "{r}");
    t.emit(joined(BOB));
    assert_eq!(events_of(&p, "peer")[0]["state"], "joined");

    // An admission lasts while the peer is joined: back again, it asks again.
    t.emit(LinkEvent::Left { pubkey: BOB.into() });
    t.emit(joined(BOB));
    let states: Vec<_> = events_of(&p, "peer")
        .iter()
        .map(|e| e["state"].clone())
        .collect();
    assert_eq!(states, vec![json!("joined"), json!("left")]);
}

#[tokio::test]
async fn the_napplet_can_remove_a_joined_peer() {
    let (t, ctx, mut s, p, id) = scripted(room("r")).await;
    t.emit(joined(BOB));
    let r = call(&ctx, &mut s, &p, admit(&id, BOB, false)).await;
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(*t.admitted.lock().unwrap(), vec![(BOB.to_string(), false)]);
    // Gone at once, whenever the transport lets go: `left` now, nothing more
    // delivered, nobody left to send to.
    let states: Vec<_> = events_of(&p, "peer")
        .iter()
        .map(|e| e["state"].clone())
        .collect();
    assert_eq!(states, vec![json!("joined"), json!("left")]);
    t.emit(LinkEvent::Received {
        from: BOB.into(),
        payload: Payload::Text("1".into()),
    });
    assert!(events_of(&p, "message").is_empty());
    let r = call(&ctx, &mut s, &p, send(&id, json!(1))).await;
    assert_eq!(r["error"], PEER_UNAVAILABLE);
    // Not joined again before the transport says it left; then `left` once.
    t.emit(joined(BOB));
    t.emit(LinkEvent::Left { pubkey: BOB.into() });
    assert_eq!(events_of(&p, "peer").len(), 2);
    // Not a peer, not asked about: nothing to answer.
    let r = call(&ctx, &mut s, &p, admit(&id, CAROL, false)).await;
    assert_eq!(r["error"], PEER_UNAVAILABLE);
}

#[tokio::test]
async fn requests_stop_at_the_cap() {
    let (t, _ctx, _s, p, _id) = scripted(admitting()).await;
    for i in 0..MAX_PENDING_REQUESTS + 5 {
        t.emit(request(&format!("{i:064x}")));
    }
    assert_eq!(events_of(&p, "request").len(), MAX_PENDING_REQUESTS);
}

#[tokio::test]
async fn the_transport_signs_with_the_napplets_presented_identity() {
    let t = Arc::new(Scripted::default());
    let (mut ctx, signer) = test_context();
    ctx.webrtc = Arc::new(Webrtc::new(t.clone()));
    let (mut s, p) = window_with(&["identity"]);
    open_ok(&ctx, &mut s, &p, room("r")).await;
    assert_eq!(*t.signers.lock().unwrap(), vec![Some(signer.public_key())]);
    // No `identity`: the runtime's choice, which may be the account.
    assert_eq!(*t.identities.lock().unwrap(), vec![None]);
}

#[tokio::test]
async fn the_account_signs_only_for_a_napplet_that_may_know_it() {
    let t = Arc::new(Scripted::default());
    let ctx = ctx_with(t.clone());
    let with_identity =
        |identity: &str| json!({ "scope": { "type": "room", "room": "r" }, "identity": identity });

    // Without the `identity` grant: no `identity` is a fresh key…
    let (mut s, p) = window();
    open_ok(&ctx, &mut s, &p, room("r")).await;
    // …and `account` is refused, before the transport is asked.
    let r = call(&ctx, &mut s, &p, open_req("o", with_identity("account"))).await;
    assert_eq!(r["error"], POLICY_DENIED);
    open_ok(&ctx, &mut s, &p, with_identity("ephemeral")).await;
    assert_eq!(
        *t.identities.lock().unwrap(),
        vec![Some(IdentityMode::Ephemeral), Some(IdentityMode::Ephemeral)]
    );

    // With it, `account` is the account.
    let (mut s, p) = window_with(&["identity"]);
    open_ok(&ctx, &mut s, &p, with_identity("account")).await;
    assert_eq!(
        t.identities.lock().unwrap().last(),
        Some(&Some(IdentityMode::Account))
    );
}

/// Make every request `sid` holds older than [`REQUEST_TTL`].
fn age_requests(ctx: &NapContext, s: &Session, sid: &str) {
    let window = s.work().session().id().unwrap();
    let windows = ctx.webrtc.windows.lock().unwrap();
    let sessions = windows[&window].sessions.lock().unwrap();
    let mut state = sessions[sid].state.lock().unwrap();
    let old = Instant::now().checked_sub(REQUEST_TTL).unwrap();
    for asked in state.requests.values_mut() {
        *asked = old;
    }
}

#[tokio::test]
async fn a_request_ends_when_its_peer_leaves_or_waits_too_long() {
    let (t, ctx, mut s, p, id) = scripted(admitting()).await;
    for i in 0..MAX_PENDING_REQUESTS {
        t.emit(request(&format!("{i:064x}")));
    }
    // Knocked and went: its place is free.
    t.emit(LinkEvent::Left {
        pubkey: format!("{:064x}", 0),
    });
    t.emit(request(BOB));
    assert_eq!(events_of(&p, "request").len(), MAX_PENDING_REQUESTS + 1);
    let r = call(&ctx, &mut s, &p, admit(&id, &format!("{:064x}", 0), true)).await;
    assert_eq!(r["error"], PEER_UNAVAILABLE, "nobody waiting");

    // The cap is reached again; once they have waited too long, a newcomer
    // is asked about, and an old one is no longer there to answer.
    t.emit(request(CAROL));
    assert_eq!(events_of(&p, "request").len(), MAX_PENDING_REQUESTS + 1);
    age_requests(&ctx, &s, &id);
    t.emit(request(CAROL));
    assert_eq!(events_of(&p, "request").len(), MAX_PENDING_REQUESTS + 2);
    let r = call(&ctx, &mut s, &p, admit(&id, BOB, true)).await;
    assert_eq!(r["error"], PEER_UNAVAILABLE, "expired");
    let r = call(&ctx, &mut s, &p, admit(&id, CAROL, true)).await;
    assert!(r.get("error").is_none(), "{r}");
}

#[tokio::test]
async fn a_send_from_the_main_thread_never_waits() {
    let (t, ctx, s, _p, id) = scripted(room("r")).await;
    t.emit(joined(BOB));
    let reply = send_now(&ctx, &s, &send(&id, json!(1))).expect("answered at once");
    assert!(reply.field("error").is_none());
    // A lock held elsewhere: not waited for.
    {
        let _held = ctx.webrtc.windows.lock().unwrap();
        assert!(send_now(&ctx, &s, &send(&id, json!(2))).is_none());
    }
    // Only sends.
    assert!(send_now(&ctx, &s, &admit(&id, BOB, false)).is_none());
    // Errors are answered here too.
    let reply = send_now(&ctx, &s, &send("webrtc-none", json!(3))).unwrap();
    assert_eq!(
        reply.field("error").and_then(Value::as_str),
        Some(SESSION_NOT_FOUND)
    );
}

#[tokio::test]
async fn a_send_from_the_main_thread_still_needs_the_grant() {
    let (t, ctx, _s, _p, id) = scripted(room("r")).await;
    t.emit(joined(BOB));
    let implemented = IMPLEMENTED_DOMAINS.iter().copied().chain(["webrtc"]);
    let mut bare = Session::with_implemented(
        NappletIdentity::new("duo", "hash"),
        std::iter::empty::<&str>(),
        implemented,
    );
    bare.on_ready();
    assert!(send_now(&ctx, &bare, &send(&id, json!(1))).is_none());
}

#[tokio::test]
async fn taking_back_neighbor_ends_only_neighborhood_sessions() {
    let (ca, _) = two();
    let (mut sa, pa) = window_with(&["neighbor"]);
    open_ok(&ca, &mut sa, &pa, room("r1")).await;
    open_ok(
        &ca,
        &mut sa,
        &pa,
        json!({ "scope": { "type": "room", "room": "r2" }, "signaling": { "neighborhood": "neighborhood://h1" } }),
    )
    .await;
    assert_eq!(ca.webrtc.open_sessions(), 2);
    ca.webrtc
        .end_neighborhood_sessions(sa.work().session().id().unwrap());
    assert_eq!(ca.webrtc.open_sessions(), 1);
}
