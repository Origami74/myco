//! Signed publish must ignore unknown JSON without copying its payload.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_napplet_runtime::dispatch::{dispatch, NapContext, Outcome};
use myco_napplet_runtime::seams::Envelope;
use myco_napplet_runtime::session::{NappletIdentity, Session};
use myco_napplet_runtime::testing::test_context;
use nostr::{Event, EventBuilder, Keys};
use serde_json::{json, Value};

struct CountingAllocator;
thread_local! {
    static ALLOCATIONS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}
fn record(bytes: usize) {
    let _ = ALLOCATIONS.try_with(|counter| {
        if let Some((calls, total)) = counter.get() {
            counter.set(Some((calls + 1, total + bytes)));
        }
    });
}
// Forward unchanged to System; count requested bytes only on this test thread.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

async fn session(ctx: &NapContext) -> Session {
    let mut session = Session::new(
        NappletIdentity::new("borrow", "fixture"),
        ["relay", "local"],
    );
    dispatch(ctx, &mut session, &Envelope::new("shell.ready")).await;
    assert!(session.is_established());
    session
}
async fn deliver(ctx: &NapContext, session: &mut Session, event: &Event) {
    ctx.sink.accept(event.clone()).await.unwrap();
    let query =
        Envelope::new("relay.query").with_field("filters", json!([{"ids": [event.id.to_hex()]}]));
    let result = dispatch(ctx, session, &query).await;
    assert_eq!(
        result.envelopes()[0].fields["events"][0]["event"]["id"],
        event.id.to_hex()
    );
    assert!(session.was_delivered(&event.id));
}
fn publish(event: Value) -> Envelope {
    Envelope::new("relay.publish")
        .with_id("publish-1")
        .with_field("event", event)
}
async fn measured(
    ctx: &NapContext,
    session: &mut Session,
    message: &Envelope,
) -> (Outcome, (usize, usize)) {
    ALLOCATIONS.with(|counter| counter.set(Some((0, 0))));
    let result = dispatch(ctx, session, message).await;
    let allocations = ALLOCATIONS.with(|counter| counter.replace(None).unwrap());
    (result, allocations)
}

#[tokio::test(flavor = "current_thread")]
async fn signed_publish_does_not_copy_ignored_extension_payloads() {
    let (ctx, _) = test_context();
    let mut session = session(&ctx).await;
    let event = EventBuilder::text_note("someone else's signed words 🌱")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    deliver(&ctx, &mut session, &event).await;
    let small = publish(serde_json::to_value(&event).unwrap());
    let mut rich = small.clone();
    rich.fields["event"]["extension"] =
        json!({"nested": [null, true, 42, {"payload": "x".repeat(1024 * 1024)}]});
    let original = rich.clone();
    dispatch(&ctx, &mut session, &small).await;
    let (small_result, small_allocs) = measured(&ctx, &mut session, &small).await;
    let (rich_result, rich_allocs) = measured(&ctx, &mut session, &rich).await;
    assert_eq!(small_result.envelopes()[0].fields["ok"], true);
    assert_eq!(rich_result.envelopes()[0].fields["ok"], true);
    assert_eq!(small_result, rich_result);
    assert_eq!(
        rich_result.envelopes()[0].fields["event"],
        serde_json::to_value(&event).unwrap()
    );
    assert_eq!(rich, original);
    eprintln!(
        "signed publish allocation calls/bytes: small={small_allocs:?}, rich={rich_allocs:?}"
    );
    assert!(
        rich_allocs.1 <= small_allocs.1 + 4096,
        "ignored extension copied: small={small_allocs:?}, rich={rich_allocs:?}"
    );
}

async fn unchanged_reply(ctx: &NapContext, session: &mut Session, message: &Envelope) -> Envelope {
    let original = message.clone();
    let result = dispatch(ctx, session, message).await;
    assert_eq!(message, &original);
    assert_eq!(result.envelopes().len(), 1);
    let reply = result.envelopes()[0].clone();
    assert_eq!(reply.id, message.id);
    reply
}

#[tokio::test]
async fn invalid_signature_precedes_delivery_checks() {
    let (ctx, _) = test_context();
    let mut session = session(&ctx).await;
    let event = EventBuilder::text_note("original")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let mut raw = serde_json::to_value(event).unwrap();
    raw["sig"] = json!("00".repeat(64));
    let reply = unchanged_reply(&ctx, &mut session, &publish(raw)).await;
    assert_eq!(reply.fields["ok"], false);
    assert_eq!(
        reply.fields["error"],
        "the event's signature does not verify"
    );
}

#[tokio::test]
async fn malformed_fields_precede_signature_checks() {
    let (ctx, _) = test_context();
    let mut session = session(&ctx).await;
    let event = EventBuilder::text_note("original")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let mut raw = serde_json::to_value(event).unwrap();
    raw["tags"] = json!(42);
    raw["sig"] = json!("00".repeat(64));
    let reply = unchanged_reply(&ctx, &mut session, &publish(raw)).await;
    assert_eq!(reply.fields["ok"], false);
    assert!(reply.fields["error"]
        .as_str()
        .unwrap()
        .starts_with("not a signed event:"));
}

#[tokio::test]
async fn undelivered_protected_event_is_refused_before_protection_check() {
    let (ctx, _) = test_context();
    let mut session = session(&ctx).await;
    let event = EventBuilder::text_note("not delivered")
        .tags([nostr::Tag::parse(["-"]).unwrap()])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let reply = unchanged_reply(
        &ctx,
        &mut session,
        &publish(serde_json::to_value(event).unwrap()),
    )
    .await;
    assert_eq!(reply.fields["ok"], false);
    assert_eq!(
        reply.fields["error"],
        "only an event delivered to this napplet can be published as it is"
    );
}

#[tokio::test]
async fn delivered_protected_event_can_be_kept_but_not_sent() {
    let (mut ctx, _) = test_context();
    let mut session = session(&ctx).await;
    let event = EventBuilder::text_note("protected")
        .tags([nostr::Tag::parse(["-"]).unwrap()])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    deliver(&ctx, &mut session, &event).await;
    let sink = std::sync::Arc::new(myco_napplet_runtime::testing::RecordingSink::new());
    ctx.sink = sink.clone();
    let mut message = publish(serde_json::to_value(&event).unwrap());
    let reply = unchanged_reply(&ctx, &mut session, &message).await;
    assert_eq!(reply.fields["ok"], false);
    assert_eq!(
        reply.fields["error"],
        "a protected event (NIP-70) can be kept here but not sent on by anyone but its author"
    );
    assert!(sink.calls().is_empty());
    message = Envelope::new("local.publish")
        .with_id("keep-1")
        .with_field("event", message.fields["event"].clone());
    let reply = unchanged_reply(&ctx, &mut session, &message).await;
    assert_eq!(reply.fields["ok"], true);
    assert_eq!(reply.fields["event"], serde_json::to_value(&event).unwrap());
    assert_eq!(sink.calls(), vec![("keep", event.id)]);
}

#[tokio::test]
async fn refused_kind_precedes_delivery_and_signature_precedes_kind() {
    let (ctx, _) = test_context();
    let mut session = session(&ctx).await;
    let event = EventBuilder::new(nostr::Kind::Metadata, "{}")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let raw = serde_json::to_value(event).unwrap();
    let reply = unchanged_reply(&ctx, &mut session, &publish(raw.clone())).await;
    assert_eq!(reply.fields["ok"], false);
    assert_eq!(
        reply.fields["error"],
        "kind 0 is not allowed under the relay grant until per-event prompts exist"
    );
    let mut invalid = raw;
    invalid["sig"] = json!("00".repeat(64));
    let reply = unchanged_reply(&ctx, &mut session, &publish(invalid)).await;
    assert_eq!(
        reply.fields["error"],
        "the event's signature does not verify"
    );
}

#[tokio::test]
async fn unsigned_drafts_remain_templates_with_host_owned_identity() {
    let (ctx, signer) = test_context();
    let mut session = session(&ctx).await;
    for sig in [Value::Null, json!("")] {
        let template = json!({"kind": 1, "content": "template 🌱", "tags": [["t", "borrow"]],
            "sig": sig, "id": "ignored", "pubkey": "ignored", "created_at": 1});
        let reply = unchanged_reply(&ctx, &mut session, &publish(template)).await;
        assert_eq!(reply.fields["ok"], true);
        let event: Event = serde_json::from_value(reply.fields["event"].clone()).unwrap();
        assert!(event.verify().is_ok());
        assert_eq!(event.pubkey, signer.public_key());
        assert_ne!(event.created_at.as_secs(), 1);
        assert_eq!(event.content, "template 🌱");
        assert_eq!(
            event.tags.iter().next().unwrap().as_slice(),
            ["t", "borrow"]
        );
    }
}

#[tokio::test]
async fn non_object_input_retains_object_guard() {
    let (ctx, _) = test_context();
    let mut session = session(&ctx).await;
    for raw in [Value::Null, json!([]), json!("not an object"), json!(42)] {
        let reply = unchanged_reply(&ctx, &mut session, &publish(raw)).await;
        assert_eq!(reply.fields["ok"], false);
        assert_eq!(reply.fields["error"], "publish needs an event template");
    }
}
