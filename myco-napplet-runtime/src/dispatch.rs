//! Envelope routing: which NAP handles a message, and whether it may be
//! handled at all.
//!
//! Three refusals live here, and they are deliberately different from each
//! other:
//!
//! - **Unrecognized type — silence.** NIP-5D: "Messages with an unrecognized
//!   `type` MUST be silently ignored." That is what lets a napplet built
//!   against a newer registry run here without erroring on every call to a
//!   domain this build has never heard of. An error reply would also tell a
//!   napplet exactly which domains exist, which is not its business.
//! - **Not yet handshaken — an error.** NAP-SHELL forbids servicing capability
//!   calls before the session is established. The type is recognized, so
//!   silence would look like a lost message.
//! - **Not granted — an error.** Every implemented domain is in the napplet's
//!   namespace whatever it was granted (see `session.rs`), so this is the one
//!   place the permission is enforced. Saying so leaks nothing the napplet
//!   could not learn by trying.

use std::sync::Arc;

use crate::nap;
use crate::seams::{
    BlobFetcher, BlobStore, Envelope, EventSink, HttpsFetcher, LaneTransport, OutboxResolver,
    RelayBackend, Signer, UploadSink,
};
use crate::session::Session;

/// What the capabilities reach the world through.
///
/// Held once and shared by every session: the seams are per-device, not
/// per-napplet. What differs per napplet is the session — its identity and its
/// grants — which is why they are separate arguments and not one object.
#[derive(Clone)]
pub struct NapContext {
    /// Signs on the user's behalf. A napplet describes an event and gets one
    /// back; it never sees a key.
    pub signer: Arc<dyn Signer>,
    /// Where events are read from.
    pub relay: Arc<dyn RelayBackend>,
    /// Where a napplet's published events are accepted — stored, shown here,
    /// and carried to other people. See [`EventSink`].
    pub sink: Arc<dyn EventSink>,
    /// The device's neighborhoods, behind NAP-NEIGHBOR. See
    /// [`nap::neighbor::NeighborHost`].
    pub neighbor: Arc<dyn nap::neighbor::NeighborHost>,
    /// NIP-65 relay planning, behind NAP-OUTBOX. See [`OutboxResolver`].
    pub outbox: Arc<dyn OutboxResolver>,
    /// Lane I/O for NAP-OUTBOX. See [`LaneTransport`].
    pub lanes: Arc<dyn LaneTransport>,
    /// This device's Blossom store — asked first for every NAP-RESOURCE
    /// `blossom:` fetch, and where a fetched blob is kept.
    pub blobs: Arc<dyn BlobStore>,
    /// Where a blob the store lacks is fetched from. See [`BlobFetcher`].
    pub fetcher: Arc<dyn BlobFetcher>,
    /// Where an NAP-RESOURCE `https:` URL is fetched. See [`HttpsFetcher`].
    pub https: Arc<dyn HttpsFetcher>,
    /// What `https:` URLs each napplet was recently delivered, and how fast
    /// it is asking — the runtime's half of the `https:` policy. One per
    /// device, like the seams; keyed by napplet inside. See
    /// [`nap::resource::HttpsMemory`].
    pub https_memory: Arc<nap::resource::HttpsMemory>,
    /// Where `resource.keep` puts a blob: this device's own Blossom, which
    /// nothing evicts. On a device `blobs` reads it too but writes fetches to
    /// the shell cache; with no cache the two are the same store.
    pub kept_blobs: Arc<dyn BlobStore>,
    /// The installed-napplet catalog behind NAP-INTENT's `available` and
    /// `handlers`. See [`nap::intent::IntentCatalog`].
    pub intents: Arc<dyn nap::intent::IntentCatalog>,
    /// Where NAP-UPLOAD puts a napplet's bytes: the user's Blossom servers.
    /// See [`UploadSink`].
    pub uploads: Arc<dyn UploadSink>,
    /// What each napplet kept through uploads no server took. One per
    /// device, like `https_memory`. See [`nap::upload::LocalUploads`].
    pub local_uploads: Arc<nap::upload::LocalUploads>,
    /// The ContextVM bridge behind NAP-CVM: its relays, and each window's
    /// sessions with servers. One per device. See [`nap::cvm::Cvm`].
    pub cvm: Arc<nap::cvm::Cvm>,
    /// Peer data channels behind NAP-WEBRTC: the transport, and each
    /// window's sessions. One per device. See [`nap::webrtc::Webrtc`].
    pub webrtc: Arc<nap::webrtc::Webrtc>,
}

/// What to do with an inbound message.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Authorize or stop the trusted shell's controller subscription. Values
    /// stay in the WebView instead of crossing JSON/JNI on every display frame.
    Gamepad { enabled: bool },
    /// Send these back to the napplet. Empty for a handled message with no
    /// reply, such as a duplicate `shell.ready`.
    Reply(Vec<Envelope>),
    /// Drop it without a word.
    Ignore,
    /// A valid NAP-LINK `link.open` the host must decide on and answer —
    /// only the host can see whether a review is already on screen. See
    /// [`nap::link`]. The host **must** answer it with
    /// [`LinkRequest::opened`](nap::link::LinkRequest::opened) or
    /// [`LinkRequest::denied`](nap::link::LinkRequest::denied); left
    /// unanswered, the napplet's call times out.
    Link(nap::link::LinkRequest),
    /// A valid NAP-INTENT `intent.invoke` for the host to resolve, open and
    /// answer — only the host holds the catalog's windows and can ask the
    /// user. See [`nap::intent`]. Answered with
    /// [`IntentRequest::handled`](nap::intent::IntentRequest::handled) or
    /// [`IntentRequest::failed`](nap::intent::IntentRequest::failed).
    Intent(nap::intent::IntentRequest),
    /// A valid NAP-INTENT `intent.launch` naming one napplet, for the host to
    /// open, or to offer for install — only the host knows what is installed
    /// and what is on screen. See [`nap::intent::LaunchRequest`]. Answered
    /// with its `accepted` or `failed`.
    Launch(nap::intent::LaunchRequest),
    /// A valid NAP-FS pick (`fs.pickFile`, `fs.pickFiles`,
    /// `fs.pickSaveFile`) for the host to put in front of the user — only the
    /// window host can show the system picker. See [`nap::fs`]. Answered with
    /// [`PickRequest::answer`](nap::fs::PickRequest::answer) or
    /// [`PickRequest::cancelled`](nap::fs::PickRequest::cancelled).
    FsPick(nap::fs::PickRequest),
}

impl Outcome {
    /// The envelopes to send, if any.
    pub fn envelopes(&self) -> &[Envelope] {
        match self {
            Self::Reply(envelopes) => envelopes,
            Self::Ignore
            | Self::Link(_)
            | Self::Intent(_)
            | Self::Launch(_)
            | Self::FsPick(_)
            | Self::Gamepad { .. } => &[],
        }
    }
}

/// Whether handling `message` changes the session — the handshake, and
/// opening or closing a subscription. Everything else reads the session for
/// the gate and nothing more.
///
/// A host uses this to decide what to hold while a call runs. A relay read
/// waits on the network for seconds; holding the session across it queues
/// every other call from that window behind it, and a napplet that fires
/// five queries at once has its fifth time out on the shim side before it
/// is even started. A stateless call can run against a snapshot instead,
/// and does — see `NappletHost::frame` in `myco-core`.
pub fn needs_session(message: &Envelope) -> bool {
    matches!(
        (message.domain(), message.action()),
        ("shell", _)
            | ("relay" | "outbox", "subscribe" | "close")
            | ("inc", "subscribe" | "unsubscribe")
            | ("gamepad", _)
    )
}

/// A refusal in the shape the message's domain reads errors in.
///
/// Most NAPs put `error` on the `.result` envelope. NAP-RESOURCE does not:
/// its shim resolves every `.result` with `result.blob` and rejects only on a
/// distinct `.error` type, so a refusal sent as a result there would hand the
/// napplet `undefined` where it expects bytes — and the napplet would fall
/// over on `blob.arrayBuffer()` with no idea it had been refused.
fn refusal(message: &Envelope, why: &str) -> Envelope {
    if message.domain() == "gamepad" {
        return nap::gamepad::blocked();
    }
    if message.domain() == "resource" {
        let mut out = Envelope::new(format!("{}.error", message.msg_type))
            .with_field("error", "blocked-by-policy")
            .with_field("message", why);
        out.id = message.id.clone();
        return out;
    }
    // NAP-UPLOAD (napplet/naps PR #33) names its refusal: "policy denied".
    // What was refused is in the log line above.
    if message.domain() == "upload" {
        return message.to_error(nap::upload::POLICY_DENIED);
    }
    // NAP-FS (napplet/naps PR #88) answers in its own `FsError` strings.
    if message.domain() == "fs" {
        return message.to_error(nap::fs::POLICY_DENIED);
    }
    // A publish result's `ok` is required (NAP-RELAY, NAP-OUTBOX): a refused
    // publish is `ok: false` beside the reason, the same shape as any other
    // failed publish, so the napplet branches on one field either way.
    // NAP-OUTBOX names its refusal too: "policy denied".
    if matches!(
        (message.domain(), message.action()),
        ("relay" | "outbox" | "local", "publish") | ("relay", "publishEncrypted")
    ) {
        let error = if message.domain() == "outbox" {
            nap::upload::POLICY_DENIED
        } else {
            why
        };
        return message
            .to_result()
            .with_field("ok", false)
            .with_field("error", error);
    }
    message.to_error(why)
}

/// Route one inbound message for one napplet's session.
pub async fn dispatch(ctx: &NapContext, session: &mut Session, message: &Envelope) -> Outcome {
    // Results travel runtime -> napplet. One arriving the other way is either a
    // confused napplet or a reflected message; either way there is nothing to
    // service.
    if message.is_result() {
        return Outcome::Ignore;
    }

    let domain = message.domain();
    if !session.implements(domain) {
        return Outcome::Ignore;
    }
    if domain == "gamepad" && !nap::gamepad::recognized(message) {
        return Outcome::Ignore;
    }
    if domain == "gamepad" && message.action() == "unsubscribe" {
        return nap::gamepad::handle(session, message);
    }

    // NAP-SHELL is the handshake, so it is reachable before the session is
    // established — it is what establishes it. Everything else is not.
    if domain != "shell" {
        if !session.is_established() {
            return Outcome::Reply(vec![refusal(
                message,
                "session not established: send shell.ready first",
            )]);
        }
        // The permission, enforced here and only here. Every implemented API
        // is in the napplet's namespace whatever it was granted, so this is the
        // boundary — and it is checked per call, so revoking a grant takes
        // effect on the next call rather than at the next reload.
        if !session.is_granted(domain) {
            // Logged because the napplet's own error is invisible from outside:
            // a refused call and a call never made look identical in logcat,
            // and telling them apart is the first question anyone asks when a
            // napplet quietly does nothing.
            tracing::info!(
                napplet = %session.identity().d_tag,
                %domain,
                action = %message.action(),
                "refused: capability not granted to this napplet"
            );
            return Outcome::Reply(vec![refusal(
                message,
                &format!("capability {domain} was not granted to this napplet"),
            )]);
        }
    }

    let outcome = match domain {
        "shell" => Outcome::Reply(nap::shell::handle(session, message)),
        "gamepad" => nap::gamepad::handle(session, message),
        "identity" => Outcome::Reply(nap::identity::handle(ctx, message).await),
        "relay" => Outcome::Reply(nap::relay::handle(ctx, session, message).await),
        "neighbor" => Outcome::Reply(nap::neighbor::handle(ctx, session, message).await),
        "outbox" => Outcome::Reply(nap::outbox::handle(ctx, session, message).await),
        "local" => Outcome::Reply(nap::local::handle(ctx, session, message).await),
        "resource" => Outcome::Reply(nap::resource::handle(ctx, session, message).await),
        "link" => nap::link::handle(message),
        "theme" => Outcome::Reply(nap::theme::handle(session, message)),
        "inc" => Outcome::Reply(nap::inc::handle(session, message)),
        "intent" => nap::intent::handle(ctx, message).await,
        "upload" => Outcome::Reply(nap::upload::handle(ctx, session, message).await),
        "fs" => nap::fs::handle(session, message),
        "cvm" => nap::cvm::handle(ctx, session, message).await,
        "webrtc" => nap::webrtc::handle(ctx, session, message).await,
        // Implemented, granted, established — and still unrouted. Reaching here
        // means the implemented set grew without a handler, which is a bug in
        // this crate rather than anything the napplet did.
        _ => Outcome::Reply(vec![message.to_error("capability is not wired up")]),
    };
    // Every event handed back is now the napplet's to keep or pass on
    // (NAP-LOCAL): recorded here, the one place every answer leaves through.
    // Live deliveries are recorded where they are made (`deliveries_for`).
    session.record_delivered(outcome.envelopes());
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::NappletIdentity;
    use crate::testing::test_context;
    use serde_json::json;

    /// A refused resource call is a `resource.bytes.error`, never a result:
    /// the shim would resolve a result with an undefined blob.
    #[tokio::test]
    async fn a_resource_refusal_is_an_error_envelope() {
        let (ctx, _signer) = test_context();
        let mut s = Session::new(NappletIdentity::new("pics", "aggregate"), ["relay"]);
        s.on_ready();
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("resource.bytes")
                .with_id("b1")
                .with_field("url", "blossom:sha256:00"),
        )
        .await;
        let r = serde_json::to_value(&out.envelopes()[0]).unwrap();
        assert_eq!(r["type"], "resource.bytes.error");
        assert_eq!(r["id"], "b1");
        assert_eq!(r["error"], "blocked-by-policy");
        assert!(r["message"].as_str().unwrap().contains("not granted"));

        // And the other domains keep the registry's result-with-error shape.
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("identity.getPublicKey").with_id("i1"),
        )
        .await;
        let r = serde_json::to_value(&out.envelopes()[0]).unwrap();
        assert_eq!(r["type"], "identity.getPublicKey.result");
        assert!(r["error"].is_string());
    }

    /// A refused publish is a failed publish: `ok: false` beside the reason,
    /// as NAP-RELAY and NAP-OUTBOX require of every publish result — both
    /// before `shell.ready` and when the domain was not granted.
    #[tokio::test]
    async fn a_refused_publish_carries_ok_false() {
        let (ctx, _signer) = test_context();
        let template = json!({"kind": 1, "content": "x"});
        for t in [
            "relay.publish",
            "relay.publishEncrypted",
            "outbox.publish",
            "local.publish",
        ] {
            for established in [false, true] {
                let mut s = Session::new(NappletIdentity::new("chat", "aggregate"), ["theme"]);
                if established {
                    s.on_ready();
                }
                let out = dispatch(
                    &ctx,
                    &mut s,
                    &Envelope::new(t)
                        .with_id("p1")
                        .with_field("event", template.clone()),
                )
                .await;
                let r = serde_json::to_value(&out.envelopes()[0]).unwrap();
                assert_eq!(r["type"], format!("{t}.result"));
                assert_eq!(r["id"], "p1");
                assert_eq!(r["ok"], false, "{t} refusal without ok: false");
                assert!(r["error"].is_string(), "{t} refusal without error");
            }
        }

        let mut s = Session::new(NappletIdentity::new("chat", "aggregate"), ["theme"]);
        s.on_ready();
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("outbox.publish")
                .with_id("p1")
                .with_field("event", template),
        )
        .await;
        let r = serde_json::to_value(&out.envelopes()[0]).unwrap();
        assert_eq!(r["error"], "policy denied");

        // A refused non-publish keeps the registry's error-only shape.
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("identity.getPublicKey").with_id("i1"),
        )
        .await;
        let r = serde_json::to_value(&out.envelopes()[0]).unwrap();
        assert!(r.get("ok").is_none());
        assert!(r["error"].is_string());
    }

    /// What `needs_session` says is stateless must leave the session as it
    /// found it — a host runs those against a snapshot and throws it away.
    #[tokio::test]
    async fn stateless_calls_do_not_change_the_session() {
        let (ctx, _signer) = test_context();
        let mut s = Session::new(
            NappletIdentity::new("chat", "aggregate"),
            ["relay", "outbox", "resource", "identity"],
        );
        s.on_ready();
        s.subscribe("keep", vec![nostr::Filter::new()]).unwrap();
        let before = s.clone();
        for (t, fields) in [
            ("relay.query", json!({"filters": {"kinds": [1]}})),
            (
                "relay.publish",
                json!({"event": {"kind": 1, "content": "x"}}),
            ),
            ("outbox.query", json!({"filters": {"kinds": [1]}})),
            ("outbox.resolveRelays", json!({"target": {}})),
            ("resource.info", json!({})),
            ("identity.getPublicKey", json!({})),
        ] {
            let mut e = Envelope::new(t).with_id("x");
            for (k, v) in fields.as_object().unwrap() {
                e = e.with_field(k.clone(), v.clone());
            }
            assert!(!needs_session(&e), "{t} was marked stateful");
            let _ = dispatch(&ctx, &mut s, &e).await;
            assert_eq!(
                s.subscription_count(),
                before.subscription_count(),
                "{t} changed the session"
            );
        }
        for t in [
            "shell.ready",
            "relay.subscribe",
            "relay.close",
            "outbox.subscribe",
            "outbox.close",
        ] {
            assert!(needs_session(&Envelope::new(t)), "{t} was marked stateless");
        }
    }

    fn session(granted: &[&str]) -> Session {
        Session::new(NappletIdentity::new("chat", "aggregate"), granted.to_vec())
    }

    /// A runtime that also implements `relay`, so the paths that only exist for
    /// a non-handshake capability can be exercised before one is wired up.
    fn session_with_relay(granted: &[&str]) -> Session {
        Session::with_implemented(
            NappletIdentity::new("chat", "aggregate"),
            granted.to_vec(),
            ["shell", "relay"],
        )
    }

    fn ready() -> Envelope {
        Envelope::new("shell.ready")
    }

    /// The whole handshake, against the JSON in NAP-SHELL.
    #[tokio::test]
    async fn the_handshake_answers_ready_with_init() {
        let (ctx, _signer) = test_context();
        let mut s = session(&[]);
        let out = dispatch(&ctx, &mut s, &ready()).await;
        let sent = out.envelopes();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            serde_json::to_value(&sent[0]).unwrap(),
            json!({
                "type": "shell.init",
                // Everything this build implements, sorted — not what the
                // napplet was granted. See `Session::available_domains`.
                "capabilities": {"domains": s.available_domains()},
                "services": []
            })
        );
        assert!(s.is_established());
    }

    /// "The runtime MUST send shell.init exactly once per napplet lifecycle."
    #[tokio::test]
    async fn init_is_sent_exactly_once_however_often_ready_arrives() {
        let (ctx, _signer) = test_context();
        let mut s = session(&[]);
        assert_eq!(dispatch(&ctx, &mut s, &ready()).await.envelopes().len(), 1);
        for _ in 0..5 {
            assert!(
                dispatch(&ctx, &mut s, &ready())
                    .await
                    .envelopes()
                    .is_empty(),
                "a duplicate shell.ready resent the environment"
            );
        }
    }

    /// "MUST NOT service capability calls for a napplet whose session has not
    /// been established by the handshake."
    #[tokio::test]
    async fn a_capability_call_before_the_handshake_is_refused() {
        let (ctx, _signer) = test_context();
        let mut s = session_with_relay(&["relay"]);
        let call = Envelope::new("relay.publish").with_id("x1");
        let out = dispatch(&ctx, &mut s, &call).await;

        let sent = out.envelopes();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].msg_type, "relay.publish.result");
        assert_eq!(sent[0].id.as_deref(), Some("x1"));
        assert!(sent[0].field("error").is_some());
        assert!(
            !s.is_established(),
            "a refused call must not establish anything"
        );
    }

    /// The permission boundary. The API is in the napplet's namespace and
    /// `supports()` says so, and the call is still refused — which is the whole
    /// point of moving the check behind the call.
    #[tokio::test]
    async fn an_ungranted_capability_is_refused_after_the_handshake() {
        let (ctx, _signer) = test_context();
        let mut s = session_with_relay(&[]);
        dispatch(&ctx, &mut s, &ready()).await;

        let call = Envelope::new("relay.publish").with_id("x1");
        let sent = dispatch(&ctx, &mut s, &call).await.envelopes().to_vec();
        assert_eq!(sent.len(), 1);
        let error = sent[0].field("error").unwrap().as_str().unwrap();
        assert!(error.contains("relay"), "unhelpful error: {error}");
        // The error model: a result carrying `error` carries nothing else —
        // except a publish's required `ok`, which is false (NAP-RELAY).
        assert_eq!(sent[0].field("ok"), Some(&serde_json::Value::Bool(false)));
        assert_eq!(sent[0].fields.len(), 2);

        // And the napplet was told the API exists, so this is a refusal it can
        // act on rather than a runtime that cannot do relay at all.
        assert!(s.offers("relay"));
        assert!(s.available_domains().contains(&"relay".to_string()));
    }

    /// A granted, implemented domain with no handler is this crate's bug, not
    /// the napplet's — but it must still fail closed rather than fall through.
    /// (`relay` has no handler yet, so a granted call lands on that path.)
    #[tokio::test]
    async fn an_unwired_capability_fails_closed() {
        let (ctx, _signer) = test_context();
        let mut s = session_with_relay(&["relay"]);
        dispatch(&ctx, &mut s, &ready()).await;

        let call = Envelope::new("relay.publish").with_id("x1");
        let sent = dispatch(&ctx, &mut s, &call).await.envelopes().to_vec();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].field("error").is_some());
    }

    /// A grant the runtime does not implement is invisible: the environment
    /// never advertises it, so a call is an unrecognized type rather than a
    /// refusal that would confirm the domain exists.
    #[tokio::test]
    async fn a_grant_for_an_unimplemented_domain_stays_silent() {
        let (ctx, _signer) = test_context();
        // `storage` is a real NAP domain this build has not implemented.
        let mut s = session(&["storage"]);
        dispatch(&ctx, &mut s, &ready()).await;
        let call = Envelope::new("storage.setItem").with_id("x1");
        assert_eq!(dispatch(&ctx, &mut s, &call).await, Outcome::Ignore);
    }

    /// NIP-5D's forward-compatibility rule: a napplet built against a newer
    /// registry must not be met with errors on every unknown call.
    #[tokio::test]
    async fn an_unrecognized_domain_is_ignored_in_silence() {
        let (ctx, _signer) = test_context();
        let mut s = session(&[]);
        dispatch(&ctx, &mut s, &ready()).await;
        for msg_type in ["future.thing", "storage.setItem", "nonsense", ""] {
            let call = Envelope::new(msg_type).with_id("x1");
            assert_eq!(
                dispatch(&ctx, &mut s, &call).await,
                Outcome::Ignore,
                "{msg_type} should have been ignored"
            );
        }
    }

    /// `shell.supports` is answered locally by the napplet from its cached
    /// environment. Over the wire it is not a message at all.
    #[tokio::test]
    async fn shell_supports_is_not_a_wire_message() {
        let (ctx, _signer) = test_context();
        let mut s = session(&[]);
        dispatch(&ctx, &mut s, &ready()).await;
        let call = Envelope::new("shell.supports")
            .with_id("x1")
            .with_field("domain", "relay");
        assert!(dispatch(&ctx, &mut s, &call).await.envelopes().is_empty());
    }

    /// A result arriving from the napplet is not something to service.
    #[tokio::test]
    async fn an_inbound_result_is_ignored() {
        let (ctx, _signer) = test_context();
        let mut s = session(&[]);
        let reflected = Envelope::new("shell.init.result").with_id("x1");
        assert_eq!(dispatch(&ctx, &mut s, &reflected).await, Outcome::Ignore);
    }

    /// The environment is scoped per napplet: a session's offered domains never
    /// depend on what another napplet was granted.
    #[tokio::test]
    async fn the_environment_is_scoped_to_one_napplet() {
        let (ctx, _signer) = test_context();
        let mut granted = session(&["shell"]);
        let mut ungranted = session(&[]);
        let a = dispatch(&ctx, &mut granted, &ready()).await.envelopes()[0].clone();
        let b = dispatch(&ctx, &mut ungranted, &ready()).await.envelopes()[0].clone();
        assert_eq!(a.field("capabilities"), b.field("capabilities"));
        assert_eq!(
            a.field("capabilities").unwrap()["domains"],
            json!(granted.available_domains())
        );
    }
}
