//! Public dispatch allocation regressions: event JSON is owned once, not serialized twice.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_napplet_runtime::dispatch::dispatch;
use myco_napplet_runtime::seams::RelayBackend;
use myco_napplet_runtime::session::{NappletIdentity, Session};
use myco_napplet_runtime::testing::test_context_with_outbox;
use myco_napplet_runtime::Envelope;
use nostr::{EventBuilder, Keys, Tag};
use serde_json::json;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}
struct CountingAllocator;
fn record(size: usize) {
    let _ = ALLOCATED.try_with(|count| {
        if let Some(bytes) = count.get() {
            count.set(Some(bytes.saturating_add(size)));
        }
    });
}
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

async fn query_allocations(domain: &str, remote: bool) {
    let (ctx, world, _) = test_context_with_outbox();
    let content = "雪🌱 café e\u{301}\n\"\\".repeat(32_768);
    let tags: Vec<Tag> = (0..64)
        .map(|i| Tag::parse(["t".to_string(), format!("étiquette-{i}-雪")]).unwrap())
        .collect();
    let event = EventBuilder::text_note(&content)
        .tags(tags)
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let expected = serde_json::to_value(&event).unwrap();
    let url = "wss://relay.example.com";
    if remote {
        world.set_fallback(&[url]);
        world.relay(url).publish(event.clone()).await.unwrap();
    } else {
        ctx.relay.publish(event.clone()).await.unwrap();
    }
    let mut session = Session::new(NappletIdentity::new("envelopes", "aggregate"), [domain]);
    session.on_ready();
    let request = Envelope::new(format!("{domain}.query"))
        .with_id("unicode")
        .with_field("filters", json!({"ids": [event.id.to_hex()]}));
    ALLOCATED.with(|count| count.set(Some(0)));
    let response = dispatch(&ctx, &mut session, &request).await;
    let allocated = ALLOCATED.with(|count| count.replace(None).unwrap());
    let frames = response.envelopes();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].msg_type, format!("{domain}.query.result"));
    assert_eq!(frames[0].id.as_deref(), Some("unicode"));
    assert!(frames[0].field("error").is_none());
    let results = frames[0].field("events").unwrap().as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["event"], expected);
    if remote && domain == "outbox" {
        assert_eq!(results[0]["sidecar"], json!({"relayHints": [url]}));
        assert_eq!(results[0].as_object().unwrap().len(), 2);
    } else {
        assert!(results[0].get("sidecar").is_none());
        assert_eq!(results[0].as_object().unwrap().len(), 1);
    }
    println!(
        "{domain} remote={remote}: {allocated} allocated bytes, {} content bytes",
        content.len()
    );
    // The in-memory relay clones the stored event once and JSON serialization
    // owns its content once. Fixed slack covers tags, routing and the ledger;
    // a third content-sized allocation is the redundant Value serialization.
    assert!(
        allocated < 2 * content.len() + 65_536,
        "{domain} remote={remote}: {allocated} allocated bytes for {} content bytes",
        content.len()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn relay_query_moves_owned_event_json() {
    query_allocations("relay", false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn outbox_query_moves_owned_event_json_with_optional_hints() {
    query_allocations("outbox", false).await;
    query_allocations("outbox", true).await;
}
