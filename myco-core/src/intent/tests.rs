//! NAP-INTENT on the host: resolution through a live host, delivery timing,
//! the Library catalog and the nsite built-in.

use super::*;
use myco_napplet_runtime::nap::intent::{IntentCatalogSnapshot, NO_HANDLER, UNSUPPORTED_ACTION};
use myco_napplet_runtime::testing::NappletBuilder;
use nostr::nips::nip19::ToBech32;
use nsite_deck::seams::{BlobStore, RelayBackend};
use nsite_deck::testing::{MemBlobs, MemRelay};
use serde_json::json;

/// A catalog a test can change under the host.
struct TestIntents(Mutex<IntentCatalogSnapshot>);

#[async_trait::async_trait]
impl IntentCatalog for TestIntents {
    async fn snapshot(&self) -> IntentCatalogSnapshot {
        self.0.lock().unwrap().clone()
    }
}

/// Hinted napplets as a test has them: the contracts each address resolves
/// to, if any.
#[derive(Default)]
struct TestHints(Mutex<BTreeMap<String, Vec<Archetype>>>);

#[async_trait::async_trait]
impl HintResolver for TestHints {
    async fn contracts(&self, hint: &HandlerHint) -> Option<Vec<Archetype>> {
        self.0.lock().unwrap().get(&hint.address).cloned()
    }
}

struct Fixture {
    host: NappletHost,
    intents: Arc<TestIntents>,
    hints: Arc<TestHints>,
    /// The app-wide review slot, as `AppRuntime` shares it.
    review: crate::napplet::ReviewSlot,
    feed: NappletAddr,
    profiles: NappletAddr,
    cards: NappletAddr,
}

fn key_of(addr: &NappletAddr) -> String {
    handler_key(&addr.author.to_bech32().unwrap(), addr.d_tag.as_deref())
}

fn address_of(addr: &NappletAddr) -> String {
    format!(
        "35129:{}:{}",
        addr.author.to_hex(),
        addr.d_tag.as_deref().unwrap()
    )
}

fn handler_for(addr: &NappletAddr, title: &str) -> IntentHandler {
    IntentHandler {
        key: key_of(addr),
        d_tag: addr.d_tag.clone().unwrap_or_default(),
        address: Some(address_of(addr)),
        title: Some(title.to_string()),
        pointer: key_of(addr),
        archetypes: vec![Archetype {
            slug: "profile".into(),
            convention: "napplet:profile/open".into(),
            params: vec!["pubkey".into()],
        }],
    }
}

impl Fixture {
    /// Only `profiles` handles `profile` (plus Myco's built-ins).
    fn only_profiles(&self) {
        let mut handlers = vec![handler_for(&self.profiles, "Profiles")];
        handlers.extend(builtin_handlers());
        *self.intents.0.lock().unwrap() = IntentCatalogSnapshot {
            handlers,
            ..IntentCatalogSnapshot::default()
        };
    }

    /// `profiles` and `cards` both handle `profile`; `default` names one.
    fn both(&self, default: Option<&NappletAddr>) {
        let mut handlers = vec![
            handler_for(&self.profiles, "Profiles"),
            handler_for(&self.cards, "Cards"),
        ];
        handlers.extend(builtin_handlers());
        *self.intents.0.lock().unwrap() = IntentCatalogSnapshot {
            handlers,
            defaults: default
                .map(|a| BTreeMap::from([("profile".to_string(), key_of(a))]))
                .unwrap_or_default(),
        };
    }

    async fn open(&self, addr: &NappletAddr) -> String {
        let opened = self
            .host
            .open(addr, Some(crate::napplet::effective_grants(&[])))
            .await
            .unwrap();
        self.host
            .frame(
                &opened.session_id,
                r#"{"channel":"napplet","message":{"type":"shell.ready"}}"#,
            )
            .await;
        opened.session_id
    }

    async fn send(&self, session: &str, message: Value) -> Vec<ToShell> {
        let frame = json!({"channel": "napplet", "message": message}).to_string();
        self.host.frame(session, &frame).await
    }

    async fn invoke(&self, session: &str, request: Value) -> Vec<ToShell> {
        // Clear the per-window cooldown: these tests invoke in quick
        // succession on purpose. `cooldown_limits_a_window` tests it.
        self.host
            .sweep_intents(Instant::now() + INVOKE_COOLDOWN + Duration::from_millis(1));
        self.send(
            session,
            json!({"type": "intent.invoke", "id": "i1", "request": request}),
        )
        .await
    }

    async fn subscribe(&self, session: &str, topic: &str) -> Vec<ToShell> {
        self.send(
            session,
            json!({"type": "inc.subscribe", "id": "s1", "topic": topic}),
        )
        .await
    }

    async fn drain(&self, session: &str) -> Vec<ToShell> {
        self.host
            .next_frames(session, Duration::from_millis(30))
            .await
    }
}

async fn fixture() -> Fixture {
    let relay = Arc::new(MemRelay::new());
    let blobs = Arc::new(MemBlobs::new());
    let mut addrs = Vec::new();
    for (d, title) in [
        ("feed", "Feed"),
        ("profiles", "Profiles"),
        ("cards", "Cards"),
    ] {
        let napplet = NappletBuilder::new()
            .d_tag(Some(d))
            .title(title)
            .archetype("profile", "napplet:profile/open")
            .build();
        for (_, bytes) in &napplet.blobs {
            blobs.put(bytes).await.unwrap();
        }
        relay.publish(napplet.manifest.clone()).await.unwrap();
        addrs.push(NappletAddr {
            author: napplet.author,
            d_tag: Some(d.to_string()),
            relays: Vec::new(),
        });
    }
    let intents = Arc::new(TestIntents(Mutex::new(IntentCatalogSnapshot::default())));
    let (mut ctx, _signer) = myco_napplet_runtime::testing::test_context();
    ctx.relay = relay;
    ctx.blobs = blobs.clone();
    ctx.kept_blobs = blobs;
    ctx.intents = intents.clone();
    let mut addrs = addrs.into_iter();
    let hints = Arc::new(TestHints::default());
    let review: crate::napplet::ReviewSlot = Arc::new(Mutex::new(None));
    let fixture = Fixture {
        host: NappletHost::new(ctx)
            .with_hint_resolver(hints.clone())
            .with_review_slot(review.clone()),
        intents,
        hints,
        review,
        feed: addrs.next().unwrap(),
        profiles: addrs.next().unwrap(),
        cards: addrs.next().unwrap(),
    };
    fixture.only_profiles();
    fixture
}

/// The napplet messages among `frames`, as JSON.
fn messages(frames: &[ToShell]) -> Vec<Value> {
    frames
        .iter()
        .filter_map(|f| match f {
            ToShell::Napplet { message } => Some(serde_json::to_value(message).unwrap()),
            _ => None,
        })
        .collect()
}

fn of_type(frames: &[ToShell], msg_type: &str) -> Vec<Value> {
    messages(frames)
        .into_iter()
        .filter(|m| m["type"] == msg_type)
        .collect()
}

fn open_command(frames: &[ToShell]) -> Option<(String, String)> {
    frames.iter().find_map(|f| match f {
        ToShell::OpenNapplet { pointer, token, .. } => Some((pointer.clone(), token.clone())),
        _ => None,
    })
}

const PROFILE: &str = "napplet:profile/open";

/// The whole path, in the order a device takes it: the payload waits while
/// the handler's window opens and its napplet boots, the caller hears back
/// once the window exists, and the payload is handed over exactly once, after
/// the handler subscribes.
#[tokio::test]
async fn a_sole_handler_opens_and_hears_the_payload_after_it_subscribes() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;

    let out = f
        .invoke(
            &feed,
            json!({"archetype": "profile", "payload": {"pubkey": "abc"}}),
        )
        .await;
    let (pointer, token) = open_command(&out).expect("the handler's window is opened");
    assert_eq!(pointer, key_of(&f.profiles));
    assert!(
        of_type(&out, "intent.invoke.result").is_empty(),
        "answered before the window exists"
    );

    // The window opens and binds the token; its napplet has not subscribed.
    let profiles = f.open(&f.profiles).await;
    assert!(f.host.bind_intent(&profiles, &token).await);
    let results = of_type(&f.drain(&feed).await, "intent.invoke.result");
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0]["result"],
        json!({"ok": true, "archetype": "profile", "action": "open", "handled": true,
               "handler": key_of(&f.profiles), "windowId": profiles, "convention": PROFILE})
    );
    // The current binding's `intent.deliver` goes at once: the window has
    // finished its handshake, and the binding holds it for `onDelivery`. The
    // sender is the caller's catalog identifier.
    let handler_frames = f.drain(&profiles).await;
    assert_eq!(
        of_type(&handler_frames, "intent.deliver"),
        vec![json!({"type": "intent.deliver",
                    "delivery": {"sender": key_of(&f.feed), "archetype": "profile",
                                 "action": "open", "convention": PROFILE,
                                 "payload": {"pubkey": "abc"}}})]
    );
    assert!(
        of_type(&handler_frames, "inc.event").is_empty(),
        "the first draft's inc.event waits until the napplet listened"
    );

    // It subscribes: the result, then the payload, from the caller.
    let out = f.subscribe(&profiles, PROFILE).await;
    let msgs = messages(&out);
    assert_eq!(msgs[0]["type"], "inc.subscribe.result");
    assert_eq!(
        msgs[1],
        json!({"type": "inc.event", "topic": PROFILE, "sender": "feed",
               "payload": {"pubkey": "abc"}})
    );
    // Once.
    assert!(of_type(&f.subscribe(&profiles, PROFILE).await, "inc.event").is_empty());
    assert!(of_type(&f.drain(&profiles).await, "inc.event").is_empty());
    assert_eq!(f.host.pending_intent_count(), 0);
}

/// A handler already running and listening hears the payload the moment its
/// window binds the token.
#[tokio::test]
async fn a_listening_handler_hears_it_at_once() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let profiles = f.open(&f.profiles).await;
    f.subscribe(&profiles, PROFILE).await;

    let out = f
        .invoke(&feed, json!({"archetype": "profile", "payload": {"n": 1}}))
        .await;
    let (_, token) = open_command(&out).unwrap();
    assert!(f.host.bind_intent(&profiles, &token).await);
    let events = of_type(&f.drain(&profiles).await, "inc.event");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["payload"], json!({"n": 1}));
}

/// A token names one napplet. Offered to another's window it binds nothing,
/// and that napplet never hears the payload, listening or not.
#[tokio::test]
async fn only_the_resolved_handler_ever_gets_the_payload() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let cards = f.open(&f.cards).await;
    f.subscribe(&cards, PROFILE).await;

    let out = f
        .invoke(
            &feed,
            json!({"archetype": "profile", "payload": {"secret": 1}}),
        )
        .await;
    let (_, token) = open_command(&out).unwrap();
    assert!(!f.host.bind_intent(&cards, &token).await, "another napplet");
    assert!(
        !f.host.bind_intent(&feed, &token).await,
        "the caller itself"
    );
    assert!(of_type(&f.drain(&cards).await, "inc.event").is_empty());

    let profiles = f.open(&f.profiles).await;
    assert!(f.host.bind_intent(&profiles, &token).await);
    assert!(!f.host.bind_intent(&profiles, &token).await, "bound once");
    assert_eq!(
        of_type(&f.subscribe(&profiles, PROFILE).await, "inc.event").len(),
        1
    );
    assert!(of_type(&f.drain(&cards).await, "inc.event").is_empty());
    assert!(!f.host.bind_intent(&cards, "not-a-token").await);
}

/// Several handlers and no default: the calling window is asked to show the
/// chooser, and the pick is opened for the caller.
#[tokio::test]
async fn several_handlers_ask_the_user_and_the_pick_is_opened() {
    let f = fixture().await;
    f.both(None);
    let feed = f.open(&f.feed).await;

    let out = f.invoke(&feed, json!({"archetype": "profile"})).await;
    let Some(ToShell::ChooseIntentHandler {
        token,
        archetype,
        candidates,
        ..
    }) = out.first().cloned()
    else {
        panic!("expected the chooser, got {out:?}");
    };
    assert_eq!(archetype, "profile");
    let keys: Vec<_> = candidates.iter().map(|c| c.key.clone()).collect();
    assert_eq!(keys, vec![key_of(&f.profiles), key_of(&f.cards)]);
    assert_eq!(
        f.host.intent_chooser_archetype(&token).as_deref(),
        Some("profile")
    );

    // A second invoke while the question is up is refused.
    let busy = f.invoke(&feed, json!({"archetype": "profile"})).await;
    assert_eq!(
        of_type(&busy, "intent.invoke.result")[0]["result"]["error"],
        INTENT_BUSY
    );

    assert!(f
        .host
        .answer_intent_chooser(&token, Some(&key_of(&f.cards))));
    let (pointer, _) = open_command(&f.drain(&feed).await).expect("the pick is opened");
    assert_eq!(pointer, key_of(&f.cards));
    assert!(!f.host.answer_intent_chooser(&token, None), "answered once");
}

#[tokio::test]
async fn a_cancelled_chooser_says_so() {
    let f = fixture().await;
    f.both(None);
    let feed = f.open(&f.feed).await;
    let out = f.invoke(&feed, json!({"archetype": "profile"})).await;
    let Some(ToShell::ChooseIntentHandler { token, .. }) = out.first().cloned() else {
        panic!("expected the chooser");
    };
    assert!(f.host.answer_intent_chooser(&token, None));
    let results = of_type(&f.drain(&feed).await, "intent.invoke.result");
    assert_eq!(results[0]["result"]["ok"], false);
    assert_eq!(results[0]["result"]["error"], USER_CANCELLED);

    // A pick that was not offered is a cancel too, never an open.
    let out = f.invoke(&feed, json!({"archetype": "profile"})).await;
    let Some(ToShell::ChooseIntentHandler { token, .. }) = out.first().cloned() else {
        panic!("expected the chooser");
    };
    assert!(f
        .host
        .answer_intent_chooser(&token, Some("npub1someoneelse:x")));
    let drained = f.drain(&feed).await;
    assert!(open_command(&drained).is_none());
    assert_eq!(
        of_type(&drained, "intent.invoke.result")[0]["result"]["error"],
        USER_CANCELLED
    );
}

/// The user's default is opened without asking; `handler: "choose"` and a
/// named handler still ask.
#[tokio::test]
async fn the_default_is_opened_and_choose_still_asks() {
    let f = fixture().await;
    f.both(Some(&f.cards));
    let feed = f.open(&f.feed).await;

    let (pointer, _) =
        open_command(&f.invoke(&feed, json!({"archetype": "profile"})).await).unwrap();
    assert_eq!(pointer, key_of(&f.cards));

    for handler in ["choose", "profiles"] {
        let out = f
            .invoke(&feed, json!({"archetype": "profile", "handler": handler}))
            .await;
        let Some(ToShell::ChooseIntentHandler { token, .. }) = out.first().cloned() else {
            panic!("{handler}: expected the chooser, got {out:?}");
        };
        f.host.answer_intent_chooser(&token, None);
        f.drain(&feed).await;
    }
}

#[tokio::test]
async fn no_handler_and_unsupported_requests_fail_at_once() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    for (request, error) in [
        (json!({"archetype": "pet"}), NO_HANDLER),
        (
            json!({"archetype": "profile", "action": "share"}),
            UNSUPPORTED_ACTION,
        ),
        (
            json!({"archetype": "profile", "convention": "napplet:person/open"}),
            nap_intent::INVALID_CONVENTION,
        ),
    ] {
        let out = f.invoke(&feed, request.clone()).await;
        assert!(open_command(&out).is_none(), "{request}");
        let results = of_type(&out, "intent.invoke.result");
        assert_eq!(results[0]["result"]["error"], error, "{request}");
        assert_eq!(results[0]["result"]["handled"], false);
    }
    assert_eq!(f.host.pending_intent_count(), 0);
}

/// A window that never binds fails the caller when the payload expires; a
/// bound payload whose napplet never listens is dropped then, silently.
#[tokio::test]
async fn unclaimed_payloads_expire() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;

    let out = f.invoke(&feed, json!({"archetype": "profile"})).await;
    let (_, token) = open_command(&out).unwrap();
    f.host
        .sweep_intents(Instant::now() + PENDING_INTENT_TTL + Duration::from_secs(1));
    let results = of_type(&f.drain(&feed).await, "intent.invoke.result");
    assert_eq!(results[0]["result"]["error"], INVOKE_FAILED);
    let profiles = f.open(&f.profiles).await;
    assert!(!f.host.bind_intent(&profiles, &token).await, "expired");

    let out = f.invoke(&feed, json!({"archetype": "profile"})).await;
    let (_, token) = open_command(&out).unwrap();
    assert!(f.host.bind_intent(&profiles, &token).await);
    f.drain(&feed).await;
    f.host
        .sweep_intents(Instant::now() + PENDING_INTENT_TTL + Duration::from_secs(1));
    assert_eq!(f.host.pending_intent_count(), 0);
    assert!(of_type(&f.subscribe(&profiles, PROFILE).await, "inc.event").is_empty());
    assert!(
        of_type(&f.drain(&feed).await, "intent.invoke.result").is_empty(),
        "the caller was already answered"
    );
}

#[tokio::test]
async fn closing_the_handler_window_drops_its_payload() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let out = f.invoke(&feed, json!({"archetype": "profile"})).await;
    let (_, token) = open_command(&out).unwrap();
    let profiles = f.open(&f.profiles).await;
    f.host.bind_intent(&profiles, &token).await;
    f.host.close(&profiles);
    assert_eq!(f.host.pending_intent_count(), 0);
}

/// The window could not open the handler, or the user declined it.
#[tokio::test]
async fn a_window_that_fails_to_open_answers_the_caller() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let out = f.invoke(&feed, json!({"archetype": "profile"})).await;
    let (_, token) = open_command(&out).unwrap();
    f.host.fail_intent(&token, USER_CANCELLED);
    let results = of_type(&f.drain(&feed).await, "intent.invoke.result");
    assert_eq!(results[0]["result"]["error"], USER_CANCELLED);
    assert_eq!(f.host.pending_intent_count(), 0);
}

#[tokio::test]
async fn a_window_may_not_invoke_in_a_burst() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let first = f.invoke(&feed, json!({"archetype": "profile"})).await;
    assert!(open_command(&first).is_some());
    let second = f
        .send(
            &feed,
            json!({"type": "intent.invoke", "id": "i2", "request": {"archetype": "profile"}}),
        )
        .await;
    assert_eq!(
        of_type(&second, "intent.invoke.result")[0]["result"]["error"],
        INTENT_BUSY
    );
}

/// `napplet:nsite/open` goes to Myco's own nsite opener, whichever way the
/// payload names the site.
#[tokio::test]
async fn an_nsite_opens_in_myco() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let keys = nostr::Keys::generate();
    let site = nsite_deck::SiteAddr {
        author: keys.public_key(),
        d_tag: Some("blog".into()),
    };
    let naddr = nostr::nips::nip19::Nip19Coordinate::new(
        nostr::nips::nip01::Coordinate::new(nostr::Kind::from(35128u16), keys.public_key())
            .identifier("blog"),
        Vec::<nostr::RelayUrl>::new(),
    )
    .to_bech32()
    .unwrap();

    let out = f
        .invoke(
            &feed,
            json!({"archetype": "nsite", "convention": NSITE_OPEN,
                   "payload": {"naddr": naddr, "kind": 35128}}),
        )
        .await;
    assert_eq!(
        out.first(),
        Some(&ToShell::OpenNsite {
            host: site.host_label()
        })
    );
    let results = of_type(&out, "intent.invoke.result");
    assert_eq!(results[0]["result"]["handler"], MYCO_HANDLER_KEY);
    assert_eq!(results[0]["result"]["convention"], NSITE_OPEN);

    let bad = f
        .invoke(
            &feed,
            json!({"archetype": "nsite", "payload": {"naddr": "nope"}}),
        )
        .await;
    assert_eq!(
        of_type(&bad, "intent.invoke.result")[0]["result"]["error"],
        INVOKE_FAILED
    );
}

#[test]
fn an_nsite_is_found_by_host_naddr_or_url() {
    let keys = nostr::Keys::generate();
    let root = nsite_deck::SiteAddr {
        author: keys.public_key(),
        d_tag: None,
    };
    let label = root.host_label();
    assert_eq!(
        nsite_host(Some(&json!({"host": label}))),
        Some(label.clone())
    );
    assert_eq!(
        nsite_host(Some(&json!({"url": format!("http://{label}.localhost/x")}))),
        Some(label.clone())
    );
    let naddr = nostr::nips::nip19::Nip19Coordinate::new(
        nostr::nips::nip01::Coordinate::new(nostr::Kind::from(15128u16), keys.public_key()),
        Vec::<nostr::RelayUrl>::new(),
    )
    .to_bech32()
    .unwrap();
    assert_eq!(
        nsite_host(Some(&json!({"naddr": format!("nostr:{naddr}")}))),
        Some(label.clone())
    );
    // A napplet's naddr is not an nsite.
    let napplet = nostr::nips::nip19::Nip19Coordinate::new(
        nostr::nips::nip01::Coordinate::new(nostr::Kind::from(35129u16), keys.public_key())
            .identifier("x"),
        Vec::<nostr::RelayUrl>::new(),
    )
    .to_bech32()
    .unwrap();
    assert_eq!(nsite_host(Some(&json!({"naddr": napplet}))), None);
    assert_eq!(nsite_host(Some(&json!({"host": "not a label"}))), None);
    assert_eq!(nsite_host(Some(&json!("just a string"))), None);
    assert_eq!(nsite_host(None), None);
}

/// A catalog change is pushed to every open napplet granted `intent` — once
/// per archetype that changed.
#[tokio::test]
async fn catalog_changes_are_pushed_as_intent_changed() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    f.drain(&feed).await;

    f.both(None);
    f.host.intents_changed().await;
    let pushed = of_type(&f.drain(&feed).await, "intent.changed");
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0]["availability"]["archetype"], "profile");
    assert_eq!(
        pushed[0]["availability"]["candidates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Nothing changed: nothing pushed.
    f.host.intents_changed().await;
    assert!(of_type(&f.drain(&feed).await, "intent.changed").is_empty());

    // A default is a change.
    f.both(Some(&f.profiles));
    f.host.intents_changed().await;
    let pushed = of_type(&f.drain(&feed).await, "intent.changed");
    assert_eq!(pushed[0]["availability"]["hasDefault"], true);
}

fn library_item(npub: &str, d: &str, archetypes: Option<Vec<LibraryArchetype>>) -> LibraryItem {
    LibraryItem {
        author_npub: npub.to_string(),
        d_tag: Some(d.to_string()),
        title: String::new(),
        url_host: String::new(),
        pinned: true,
        added_at: 0,
        kind: LibraryKind::Napplet,
        granted: Vec::new(),
        denied: Vec::new(),
        pointer: String::new(),
        reviewed: Vec::new(),
        preinstalled: false,
        archetypes,
    }
}

#[test]
fn the_catalog_is_the_librarys_declared_roles_and_myco() {
    let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
    let profile = LibraryArchetype {
        slug: "profile".into(),
        convention: PROFILE.into(),
        params: vec!["pubkey".into()],
    };
    let mut titled = library_item(&npub, "profiles", Some(vec![profile.clone()]));
    titled.title = "Profiles".into();
    titled.pointer = "naddr1whatever".into();
    let library = vec![
        titled,
        library_item(&npub, "cards", Some(vec![profile])),
        library_item(&npub, "none", Some(Vec::new())),
        library_item(&npub, "unknown", None),
    ];
    let catalog = catalog_from(
        &library,
        &BTreeMap::from([("profile".to_string(), format!("{npub}:cards"))]),
    );
    let keys: Vec<_> = catalog.handlers.iter().map(|h| h.key.clone()).collect();
    assert_eq!(
        keys,
        vec![
            format!("{npub}:profiles"),
            format!("{npub}:cards"),
            MYCO_HANDLER_KEY.to_string()
        ]
    );
    assert_eq!(catalog.handlers[0].title.as_deref(), Some("Profiles"));
    assert_eq!(catalog.handlers[0].pointer, "naddr1whatever");
    assert_eq!(catalog.handlers[1].title.as_deref(), Some("cards"));
    assert_eq!(catalog.handlers[1].pointer, format!("{npub}:cards"));
    // What a `handlerHint` is matched against, and the params the Library kept.
    let hex = nostr::PublicKey::parse(&npub).unwrap().to_hex();
    assert_eq!(
        catalog.handlers[0].address.as_deref(),
        Some(format!("35129:{hex}:profiles").as_str())
    );
    assert_eq!(catalog.handlers[0].archetypes[0].params, vec!["pubkey"]);
    assert_eq!(catalog.handlers[2].address, None, "Myco's own handler");

    let views = archetype_views(&library, &catalog.defaults);
    let names: Vec<_> = views.iter().map(|v| v.archetype.clone()).collect();
    assert_eq!(names, vec!["nsite", "profile"]);
    assert_eq!(views[1].default_key, format!("{npub}:cards"));
    assert_eq!(views[1].candidates.len(), 2);
    assert_eq!(views[0].candidates[0].title, "Myco");
}

fn tmp(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "myco-intent-test-{}-{}-{}",
        std::process::id(),
        tag,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

/// An entry installed before NAP-INTENT has no recorded roles: the catalog
/// fills them from the served manifest the first time it is read, and a
/// served version that moves rewrites them.
#[tokio::test]
async fn archetypes_are_backfilled_and_follow_the_served_version() {
    let dir = tmp("backfill");
    let content = Arc::new(Content::open(&dir).unwrap());
    let keys = nostr::Keys::generate();
    let npub = keys.public_key().to_bech32().unwrap();
    let v1 = NappletBuilder::new()
        .keys(keys.clone())
        .d_tag(Some("profiles"))
        .archetype("profile", PROFILE)
        .created_at(1_000)
        .build();
    content.relay().publish(v1.manifest.clone()).await.unwrap();
    content.add_napplet_to_library(
        &npub,
        Some("profiles"),
        Some("Profiles"),
        "host",
        Vec::new(),
        Vec::new(),
        "",
        0,
    );
    let entry = |content: &Content| {
        content
            .library_snapshot()
            .into_iter()
            .find(|i| i.d_tag.as_deref() == Some("profiles"))
            .unwrap()
    };
    assert_eq!(entry(&content).archetypes, None);

    let intents = LibraryIntents::new(content.clone(), Default::default());
    let catalog = intents.snapshot().await;
    assert!(
        catalog
            .handlers
            .iter()
            .any(|h| h.key == format!("{npub}:profiles")),
        "the backfilled napplet is a candidate"
    );
    assert_eq!(
        entry(&content).archetypes,
        Some(vec![LibraryArchetype {
            slug: "profile".into(),
            convention: PROFILE.into(),
            params: Vec::new(),
        }])
    );

    // v2 declares another role; pinning it rewrites the entry.
    let v2 = NappletBuilder::new()
        .keys(keys)
        .d_tag(Some("profiles"))
        .archetype("profile", PROFILE)
        .archetype("dm", "napplet:dm/open")
        .created_at(2_000)
        .build();
    content.pin(&v2.manifest);
    assert_eq!(entry(&content).archetypes.unwrap().len(), 2);
    // An older one never moves it back.
    content.pin(&v1.manifest);
    assert_eq!(entry(&content).archetypes.unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Every Library write wakes the `intent.changed` watcher.
#[tokio::test]
async fn a_library_write_wakes_the_watcher() {
    let dir = tmp("notify");
    let content = Content::open(&dir).unwrap();
    let changed = content.library_changed();
    content.add_napplet_to_library(
        "npub1x",
        Some("d"),
        None,
        "host",
        Vec::new(),
        Vec::new(),
        "",
        0,
    );
    tokio::time::timeout(Duration::from_secs(1), changed.notified())
        .await
        .expect("the write left a permit");
    let _ = std::fs::remove_dir_all(&dir);
}

// --- napplet.link ----------------------------------------------------------

impl Fixture {
    /// A napplet's `link.open`. The link gate's cooldown is device-wide, so
    /// each test opens at most one link through it.
    async fn link(&self, session: &str, url: &str) -> Vec<ToShell> {
        self.send(
            session,
            json!({"type": "link.open", "id": "l1", "url": url}),
        )
        .await
    }
}

fn link_status(frames: &[ToShell]) -> (String, Option<String>) {
    let results = of_type(frames, "link.open.result");
    assert_eq!(results.len(), 1, "{frames:?}");
    (
        results[0]["status"].as_str().unwrap().to_string(),
        results[0]["error"].as_str().map(str::to_string),
    )
}

/// The headline: a napplet opening `https://napplet.link/profile/open?…`
/// takes the intent path — the handler's window, never the browser — and
/// the handler hears the query as its payload, from the napplet that linked.
/// The linking napplet hears `link.open.result` and nothing else.
#[tokio::test]
async fn a_napplet_link_from_a_napplet_opens_the_handler() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;

    let out = f
        .link(&feed, "https://napplet.link/profile/open?pubkey=abc")
        .await;
    assert!(
        !out.iter()
            .any(|f| matches!(f, ToShell::OpenExternal { .. })),
        "a napplet.link went to the browser"
    );
    let (pointer, token) = open_command(&out).expect("the handler's window is opened");
    assert_eq!(pointer, key_of(&f.profiles));
    assert_eq!(link_status(&out), ("opened".into(), None));

    let profiles = f.open(&f.profiles).await;
    assert!(f.host.bind_intent(&profiles, &token).await);
    assert!(
        messages(&f.drain(&feed).await).is_empty(),
        "the linking napplet heard more than its link result"
    );
    let events = of_type(&f.subscribe(&profiles, PROFILE).await, "inc.event");
    assert_eq!(
        events,
        vec![
            json!({"type": "inc.event", "topic": PROFILE, "sender": "feed",
                    "payload": {"pubkey": "abc"}})
        ]
    );
}

#[tokio::test]
async fn a_napplet_link_nothing_handles_is_denied_with_the_reason() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let out = f.link(&feed, "napplet:pet/open?name=rex").await;
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(
        link_status(&out),
        ("denied".into(), Some(NO_HANDLER.into()))
    );
}

/// Several handlers: the chooser goes up over the linking window and the
/// link counts as opened. A cancel tells nobody anything — the napplet
/// already has its answer.
#[tokio::test]
async fn a_napplet_link_with_several_handlers_asks_the_user() {
    let f = fixture().await;
    f.both(None);
    let feed = f.open(&f.feed).await;
    let out = f.link(&feed, "https://napplet.link/profile/open").await;
    let Some(ToShell::ChooseIntentHandler { token, .. }) = out.first().cloned() else {
        panic!("expected the chooser first, got {out:?}");
    };
    assert_eq!(link_status(&out), ("opened".into(), None));

    assert!(f.host.answer_intent_chooser(&token, None));
    assert!(messages(&f.drain(&feed).await).is_empty());
}

/// From outside the app: one command for the window host, never a frame for
/// a napplet; a chooser is answered by calling again with the pick.
#[tokio::test]
async fn a_napplet_link_from_outside_the_app() {
    let f = fixture().await;
    let url = "https://napplet.link/profile/open?pubkey=abc";

    let opened = f.host.open_link(url, None).await;
    assert_eq!(opened["channel"], "open-napplet");
    assert_eq!(opened["pointer"], key_of(&f.profiles).as_str());
    let profiles = f.open(&f.profiles).await;
    assert!(
        f.host
            .bind_intent(&profiles, opened["token"].as_str().unwrap())
            .await
    );
    let events = of_type(&f.subscribe(&profiles, PROFILE).await, "inc.event");
    assert_eq!(events[0]["sender"], LINK_SENDER);
    assert_eq!(events[0]["payload"], json!({"pubkey": "abc"}));

    f.both(None);
    let asked = f.host.open_link(url, None).await;
    assert_eq!(asked["channel"], "choose-intent-handler");
    assert_eq!(asked["candidates"].as_array().unwrap().len(), 2);
    // Two links in a row both ask: nothing is held open for no window.
    let again = f.host.open_link(url, None).await;
    assert_eq!(again["channel"], "choose-intent-handler");

    let picked = f.host.open_link(url, Some(&key_of(&f.cards))).await;
    assert_eq!(picked["channel"], "open-napplet");
    assert_eq!(picked["pointer"], key_of(&f.cards).as_str());
    let stale = f.host.open_link(url, Some("npub1gone:x")).await;
    assert_eq!(stale["channel"], "link-refused");
}

#[tokio::test]
async fn a_napplet_link_from_outside_that_nothing_handles_offers_the_web() {
    let f = fixture().await;
    let refused = f.host.open_link("napplet:pet/open?name=a+b", None).await;
    assert_eq!(
        refused,
        json!({"channel": "link-refused", "error": NO_HANDLER, "archetype": "pet",
               "webUrl": "https://napplet.link/pet/open?name=a%2Bb"})
    );
    // A page on the host that names no role goes back to the browser as is.
    let home = f.host.open_link("https://napplet.link/about", None).await;
    assert_eq!(home["channel"], "link-refused");
    assert_eq!(home["webUrl"], "https://napplet.link/about");
    let bad = f.host.open_link("napplet:pet/open?a=%", None).await;
    assert_eq!(bad["channel"], "link-refused");
    assert_eq!(bad["webUrl"], "");
}

/// Myco's own `nsite` role answers a link too.
#[tokio::test]
async fn a_napplet_link_can_open_an_nsite() {
    let f = fixture().await;
    let npub = nostr::Keys::generate().public_key().to_bech32().unwrap();
    let out = f
        .host
        .open_link(
            &format!("https://napplet.link/nsite/open?host={npub}"),
            None,
        )
        .await;
    assert_eq!(out["channel"], "open-nsite", "{out}");
}

/// A handler whose window is not through its handshake yet gets
/// `intent.deliver` with its `shell.init`, not before: the binding that holds
/// a delivery for `onDelivery` is installed by then.
#[tokio::test]
async fn intent_deliver_waits_for_the_handshake() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let out = f
        .invoke(&feed, json!({"archetype": "profile", "payload": {"n": 2}}))
        .await;
    let (_, token) = open_command(&out).unwrap();

    let opened = f
        .host
        .open(&f.profiles, Some(crate::napplet::effective_grants(&[])))
        .await
        .unwrap();
    let profiles = opened.session_id;
    assert!(f.host.bind_intent(&profiles, &token).await);
    assert!(of_type(&f.drain(&profiles).await, "intent.deliver").is_empty());

    let out = f.send(&profiles, json!({"type": "shell.ready"})).await;
    let types: Vec<String> = messages(&out)
        .iter()
        .map(|m| m["type"].as_str().unwrap().to_string())
        .collect();
    let init = types.iter().position(|t| t == "shell.init").unwrap();
    let deliver = types.iter().position(|t| t == "intent.deliver").unwrap();
    assert!(init < deliver, "{types:?}");
    assert_eq!(
        of_type(&out, "intent.deliver")[0]["delivery"]["payload"],
        json!({"n": 2})
    );
    // Once.
    let again = f.send(&profiles, json!({"type": "shell.ready"})).await;
    assert!(of_type(&again, "intent.deliver").is_empty());
}

fn hint_for(addr: &NappletAddr) -> Value {
    json!({"address": address_of(addr), "relays": ["wss://relay.example"]})
}

/// An installed recommendation is opened over the chooser; the user's
/// default still wins over it.
#[tokio::test]
async fn an_installed_hint_is_opened_unless_there_is_a_default() {
    let f = fixture().await;
    f.both(None);
    let feed = f.open(&f.feed).await;
    let out = f
        .invoke(
            &feed,
            json!({"archetype": "profile", "handlerHint": hint_for(&f.cards)}),
        )
        .await;
    assert_eq!(open_command(&out).unwrap().0, key_of(&f.cards));

    f.both(Some(&f.profiles));
    let out = f
        .invoke(
            &feed,
            json!({"archetype": "profile", "handlerHint": hint_for(&f.cards)}),
        )
        .await;
    assert_eq!(open_command(&out).unwrap().0, key_of(&f.profiles));
}

/// What the window host does with a `review-napplet`: fetch it, so the
/// app-wide slot shows that napplet's review.
fn show_review(f: &Fixture, pointer: &str) {
    *f.review.lock().unwrap() = Some(crate::napplet::NappletReview {
        pointer: pointer.to_string(),
        intent_token: String::new(),
        loading: false,
        installing: false,
        added: false,
        installed: false,
        ready: false,
        unreviewed: Vec::new(),
        update_available: false,
        already_installed: false,
        grants: Vec::new(),
        title: String::new(),
        description: String::new(),
        requires: Vec::new(),
        optional: Vec::new(),
        unsupported: Vec::new(),
        icon: None,
        error: String::new(),
        manifest: None,
    });
}

fn review_command(frames: &[ToShell]) -> Option<String> {
    frames.iter().find_map(|f| match f {
        ToShell::ReviewNapplet { pointer } => Some(pointer.clone()),
        _ => None,
    })
}

/// Only `profiles` is installed; `cards` is recommended. Myco looks its
/// manifest up, puts its review up over the caller and answers `ok` at once.
/// Returns the caller's window and the review's pointer.
async fn hint_cards(f: &Fixture) -> (String, String) {
    f.hints.0.lock().unwrap().insert(
        address_of(&f.cards),
        vec![handler_for(&f.cards, "Cards").archetypes[0].clone()],
    );
    let feed = f.open(&f.feed).await;
    let out = f
        .invoke(
            &feed,
            json!({"archetype": "profile", "payload": {"pubkey": "abc"},
                   "handlerHint": hint_for(&f.cards)}),
        )
        .await;
    assert!(
        open_command(&out).is_none(),
        "profiles is not opened instead"
    );
    assert_eq!(
        of_type(&out, "intent.invoke.result")[0]["result"],
        json!({"ok": true, "archetype": "profile", "action": "open", "handled": true,
               "handler": key_of(&f.cards), "convention": PROFILE})
    );
    let review = review_command(&out).expect("the review is put up");
    let parsed = NappletAddr::parse(&review).unwrap();
    assert_eq!(parsed.author, f.cards.author);
    assert_eq!(parsed.d_tag.as_deref(), Some("cards"));
    assert_eq!(parsed.relays, vec!["wss://relay.example"]);
    show_review(f, &review);
    (feed, review)
}

/// The user adds `cards` from its review: the Library changes.
async fn add_cards(f: &Fixture) {
    f.both(None);
    f.host.intents_changed().await;
}

/// A recommended napplet that is not installed: once the user adds it from
/// its review, the payload waits on that review's Open — nothing opens by
/// itself — and reaches the napplet when it opens with the token.
#[tokio::test]
async fn an_added_hint_gets_its_payload_through_the_reviews_open() {
    let f = fixture().await;
    let (feed, _) = hint_cards(&f).await;
    add_cards(&f).await;

    let frames = f.drain(&feed).await;
    assert!(open_command(&frames).is_none(), "nothing opens by itself");
    assert!(
        of_type(&frames, "intent.invoke.result").is_empty(),
        "the caller was answered once, already"
    );
    let token = f
        .review
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .intent_token
        .clone();
    assert!(!token.is_empty(), "the review's Open carries the payload");

    // Open: the new window binds the token and hears the payload.
    let cards = f.open(&f.cards).await;
    assert!(f.host.bind_intent(&cards, &token).await);
    let delivered = of_type(&f.drain(&cards).await, "intent.deliver");
    assert_eq!(delivered.len(), 1);
    assert_eq!(
        delivered[0]["delivery"]["payload"],
        json!({"pubkey": "abc"})
    );
    assert_eq!(delivered[0]["delivery"]["sender"], key_of(&f.feed));
}

/// Accepted, then the caller's window closes: the payload still reaches the
/// napplet once it is added — delivery does not depend on the source.
#[tokio::test]
async fn an_accepted_hint_outlives_the_callers_window() {
    let f = fixture().await;
    let (feed, _) = hint_cards(&f).await;
    f.host.close(&feed);
    add_cards(&f).await;
    let token = f
        .review
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .intent_token
        .clone();
    assert!(!token.is_empty());
    let cards = f.open(&f.cards).await;
    assert!(f.host.bind_intent(&cards, &token).await);
    assert_eq!(of_type(&f.drain(&cards).await, "intent.deliver").len(), 1);
}

/// The review that was put up is gone — replaced by another, say — when the
/// napplet is installed some other way: the request is dropped. No window
/// opens and no other review gets the payload.
#[tokio::test]
async fn an_added_hint_without_its_review_is_dropped() {
    let f = fixture().await;
    let (feed, _) = hint_cards(&f).await;
    show_review(
        &f,
        &format!(
            "{}:other",
            nostr::Keys::generate().public_key().to_bech32().unwrap()
        ),
    );
    add_cards(&f).await;
    assert!(open_command(&f.drain(&feed).await).is_none());
    assert!(f
        .review
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .intent_token
        .is_empty());
    assert_eq!(f.host.pending_intent_count(), 0);
}

/// The review is closed without adding the app: the request is resolved as
/// if there had been no hint — here, the one installed handler.
#[tokio::test]
async fn a_declined_hint_falls_back_to_what_is_installed() {
    let f = fixture().await;
    let newapp = NappletAddr {
        author: nostr::Keys::generate().public_key(),
        d_tag: Some("newapp".into()),
        relays: Vec::new(),
    };
    f.hints.0.lock().unwrap().insert(
        address_of(&newapp),
        vec![Archetype {
            slug: "profile".into(),
            convention: PROFILE.into(),
            params: Vec::new(),
        }],
    );
    let feed = f.open(&f.feed).await;
    let out = f
        .invoke(
            &feed,
            json!({"archetype": "profile", "handlerHint": hint_for(&newapp)}),
        )
        .await;
    let review = out
        .iter()
        .find_map(|f| match f {
            ToShell::ReviewNapplet { pointer } => Some(pointer.clone()),
            _ => None,
        })
        .unwrap();
    f.host.review_closed(&review).await;
    let frames = f.drain(&feed).await;
    let (pointer, _) = open_command(&frames).expect("the installed handler is opened");
    assert_eq!(pointer, key_of(&f.profiles));
    assert!(of_type(&frames, "intent.invoke.result").is_empty());
}

/// A hint that is not found, or whose manifest does not take the request,
/// is no reason to fail: the request resolves without it.
#[tokio::test]
async fn an_unusable_hint_is_ignored() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let unknown = NappletAddr {
        author: nostr::Keys::generate().public_key(),
        d_tag: Some("nowhere".into()),
        relays: Vec::new(),
    };
    let out = f
        .invoke(
            &feed,
            json!({"archetype": "profile", "handlerHint": hint_for(&unknown)}),
        )
        .await;
    assert_eq!(open_command(&out).unwrap().0, key_of(&f.profiles));

    // Found, but it only edits profiles.
    f.hints.0.lock().unwrap().insert(
        address_of(&unknown),
        vec![Archetype {
            slug: "profile".into(),
            convention: "napplet:profile/edit".into(),
            params: Vec::new(),
        }],
    );
    let out = f
        .invoke(
            &feed,
            json!({"archetype": "profile", "handlerHint": hint_for(&unknown)}),
        )
        .await;
    assert_eq!(open_command(&out).unwrap().0, key_of(&f.profiles));

    // Nothing installed and nothing usable recommended: no handler.
    let out = f
        .invoke(
            &feed,
            json!({"archetype": "pet", "handlerHint": hint_for(&unknown)}),
        )
        .await;
    assert_eq!(
        of_type(&out, "intent.invoke.result")[0]["result"]["error"],
        NO_HANDLER
    );
}

/// A delivery's `sender` is the calling napplet's catalog identifier for the
/// current binding, and its `d` tag for the first draft's `inc.event`.
#[tokio::test]
async fn a_sender_is_named_both_ways() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let profiles = f.open(&f.profiles).await;
    f.subscribe(&profiles, PROFILE).await;
    let out = f.invoke(&feed, json!({"archetype": "profile"})).await;
    let (_, token) = open_command(&out).unwrap();
    assert!(f.host.bind_intent(&profiles, &token).await);
    let frames = f.drain(&profiles).await;
    assert_eq!(
        of_type(&frames, "intent.deliver")[0]["delivery"]["sender"],
        key_of(&f.feed)
    );
    assert_eq!(of_type(&frames, "inc.event")[0]["sender"], "feed");
}

async fn launch(f: &Fixture, session: &str, address: &str) -> Vec<ToShell> {
    // Clear the per-window cooldown, as `Fixture::invoke` does.
    f.host
        .sweep_intents(Instant::now() + INVOKE_COOLDOWN + Duration::from_millis(1));
    f.send(
        session,
        json!({"type": "intent.launch", "id": "l1",
               "target": {"address": address, "relays": ["wss://relay.example"]}}),
    )
    .await
}

fn notes() -> NappletAddr {
    NappletAddr {
        author: nostr::Keys::generate().public_key(),
        d_tag: Some("notes".into()),
        relays: Vec::new(),
    }
}

/// `intent.launch` of a napplet that is not installed: its review goes up
/// over the caller, which hears `ok` with the target's catalog identifier.
/// A default for a role the target might fill changes nothing.
#[tokio::test]
async fn launch_reviews_a_napplet_that_is_not_installed() {
    let f = fixture().await;
    f.both(Some(&f.profiles));
    let feed = f.open(&f.feed).await;
    let notes = notes();
    let out = launch(&f, &feed, &address_of(&notes)).await;
    let parsed = NappletAddr::parse(&review_command(&out).expect("the review is put up")).unwrap();
    assert_eq!(parsed.author, notes.author);
    assert_eq!(parsed.d_tag.as_deref(), Some("notes"));
    assert_eq!(parsed.relays, vec!["wss://relay.example"]);
    assert!(open_command(&out).is_none());
    assert_eq!(
        of_type(&out, "intent.launch.result")[0]["result"],
        json!({"ok": true, "handler": key_of(&notes)})
    );
}

/// `intent.launch` of an installed napplet — with no role at all — puts its
/// review up too: the sheet says it is installed and offers Open, so opening
/// is the user's tap. Nothing opens by itself and nothing is delivered.
#[tokio::test]
async fn launch_of_an_installed_napplet_shows_its_review() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let notes = notes();
    f.intents.0.lock().unwrap().handlers = vec![handler_for(&notes, "Notes")];
    let out = launch(&f, &feed, &address_of(&notes)).await;
    assert!(open_command(&out).is_none(), "{out:?}");
    let parsed = NappletAddr::parse(&review_command(&out).expect("its review")).unwrap();
    assert_eq!(parsed.author, notes.author);
    assert_eq!(
        of_type(&out, "intent.launch.result")[0]["result"],
        json!({"ok": true, "handler": key_of(&notes)})
    );
    assert_eq!(f.host.pending_intent_count(), 0);
}

/// Installed or not, a launch passes the same gate: inside the review
/// cooldown both are refused alike, so the answer never says which.
#[tokio::test]
async fn launch_does_not_say_what_is_installed() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let installed = notes();
    f.intents.0.lock().unwrap().handlers = vec![handler_for(&installed, "Notes")];
    let absent = format!(
        "35129:{}:absent",
        nostr::Keys::generate().public_key().to_hex()
    );
    assert_eq!(
        of_type(&launch(&f, &feed, &absent).await, "intent.launch.result")[0]["result"]["ok"],
        true
    );
    for target in [address_of(&installed), absent.clone()] {
        assert_eq!(
            of_type(&launch(&f, &feed, &target).await, "intent.launch.result")[0]["result"],
            json!({"ok": false, "error": nap_intent::LAUNCH_REJECTED}),
            "{target}"
        );
    }
}

/// A root napplet (kind 15129) can be launched too.
#[tokio::test]
async fn launch_names_a_root_napplet() {
    let f = fixture().await;
    let feed = f.open(&f.feed).await;
    let author = nostr::Keys::generate().public_key();
    let out = launch(&f, &feed, &format!("15129:{}:", author.to_hex())).await;
    let review = out.iter().find_map(|f| match f {
        ToShell::ReviewNapplet { pointer } => Some(pointer.clone()),
        _ => None,
    });
    let parsed = NappletAddr::parse(&review.unwrap()).unwrap();
    assert_eq!(parsed.author, author);
    assert_eq!(parsed.d_tag, None);
    assert_eq!(
        of_type(&out, "intent.launch.result")[0]["result"]["handler"],
        author.to_bech32().unwrap()
    );
}

// Settings projection differential coverage.
// Keep the former catalog-based projection as an independent behavior oracle.
fn catalog_settings_views(
    library: &[LibraryItem],
    defaults: &BTreeMap<String, String>,
) -> Vec<IntentArchetypeView> {
    let catalog = catalog_from(library, defaults);
    nap_intent::archetypes(&catalog)
        .into_iter()
        .map(|archetype| (nap_intent::candidates(&catalog, &archetype), archetype))
        .map(|(candidates, archetype)| {
            let default_key = candidates
                .iter()
                .find(|c| c.is_default)
                .map(|c| c.key.clone())
                .unwrap_or_default();
            IntentArchetypeView {
                archetype,
                default_key,
                candidates: candidates
                    .into_iter()
                    .map(|c| IntentCandidateView {
                        title: c.title.clone().unwrap_or_else(|| c.d_tag.clone()),
                        key: c.key,
                        pointer: c.pointer,
                    })
                    .collect(),
            }
        })
        .collect()
}

fn settings_item() -> LibraryItem {
    serde_json::from_value(serde_json::json!({
        "authorNpub": "invalid-author", "dTag": "app", "title": "App",
        "urlHost": "", "pinned": true, "addedAt": 0, "kind": "napplet",
        "archetypes": [
            {"slug": "z", "convention": "napplet:z/open", "params": ["id"]},
            {"slug": "a", "convention": "invalid"},
            {"slug": "z", "convention": "napplet:z/share"},
            {"slug": "z", "convention": "napplet:z/open", "params": ["other"]},
            {"slug": "nsite", "convention": ""},
            {"slug": "", "convention": ""}
        ]
    }))
    .unwrap()
}

#[test]
fn settings_projection_matches_catalog_for_titles_pointers_authors_and_defaults() {
    use nostr::nips::nip19::ToBech32;
    let valid = nostr::PublicKey::from_hex(
        "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    )
    .unwrap()
    .to_bech32()
    .unwrap();
    // Empty authors combine with missing/empty d-tags and empty defaults below:
    // an empty handler key remains a candidate, not a reason to drop the row.
    for author in ["", "invalid-author", valid.as_str(), "myco"] {
        for d_tag in [None, Some(""), Some("app")] {
            for title in ["", "App", "  "] {
                for pointer in ["", "naddr-with-relay-hints"] {
                    let mut item = settings_item();
                    item.author_npub = author.into();
                    item.d_tag = d_tag.map(str::to_string);
                    item.title = title.into();
                    item.pointer = pointer.into();
                    let key = handler_key(author, d_tag);
                    for default in ["", "missing", "myco", key.as_str()] {
                        let defaults = ["", "a", "z", "nsite", "absent"]
                            .map(|slug| (slug.into(), default.into()))
                            .into();
                        let library = [item.clone(), item.clone()];
                        assert_eq!(
                            archetype_views(&library, &defaults),
                            catalog_settings_views(&library, &defaults),
                            "author={author}, d={d_tag:?}, title={title:?}, pointer={pointer}, default={default}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn settings_projection_matches_catalog_for_missing_roles_kinds_and_library_order() {
    let mut library = Vec::new();
    for kind in [LibraryKind::Nsite, LibraryKind::Napplet] {
        for roles in [None, Some(Vec::new()), settings_item().archetypes] {
            let mut item = settings_item();
            item.kind = kind;
            item.archetypes = roles;
            item.title = format!("entry {}", library.len());
            library.push(item);
        }
    }
    for length in 0..=library.len() {
        for defaults in [
            BTreeMap::new(),
            BTreeMap::from([("nsite".into(), "myco".into())]),
        ] {
            let entries = &library[..length];
            assert_eq!(
                archetype_views(entries, &defaults),
                catalog_settings_views(entries, &defaults)
            );
            let reversed: Vec<_> = entries.iter().rev().cloned().collect();
            assert_eq!(
                archetype_views(&reversed, &defaults),
                catalog_settings_views(&reversed, &defaults)
            );
        }
    }
}

#[test]
fn settings_projection_keeps_distinct_entries_but_deduplicates_each_entries_roles() {
    let first = settings_item();
    let mut second = first.clone();
    second.title = "Second".into();
    let rows = archetype_views(&[first, second], &BTreeMap::new());
    assert_eq!(
        rows.iter()
            .map(|r| r.archetype.as_str())
            .collect::<Vec<_>>(),
        ["", "a", "nsite", "z"]
    );
    assert_eq!(
        rows[3]
            .candidates
            .iter()
            .map(|c| c.title.as_str())
            .collect::<Vec<_>>(),
        ["App", "Second"]
    );
    assert_eq!(
        rows[2].candidates.last().unwrap(),
        &IntentCandidateView {
            key: "myco".into(),
            title: "Myco".into(),
            pointer: String::new(),
        }
    );
    assert!(rows.iter().all(|row| row.default_key.is_empty()));
}
