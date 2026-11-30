//! End-to-end identity list allocation regression, including the relay fixture's copy.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_napplet_runtime::nap::identity;
use myco_napplet_runtime::seams::Envelope;
use myco_napplet_runtime::testing::test_context;
use nostr::{EventBuilder, Kind, Tag};

struct CountingAllocator;
thread_local! {
    static KEY_ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}
fn record(size: usize) {
    if size == 64 {
        let _ = KEY_ALLOCATIONS.try_with(|count| {
            if let Some(n) = count.get() {
                count.set(Some(n + 1));
            }
        });
    }
}
// Forward the allocation's original layout to System; only this thread is counted.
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

#[tokio::test]
async fn identity_lists_allocate_key_strings_only_for_unique_answers() {
    const UNIQUE: usize = 128;
    const REPEATS: usize = 32;
    let (mut ctx, _) = test_context();
    let keys = nostr::Keys::generate();
    ctx.signer = std::sync::Arc::new(myco_napplet_runtime::testing::TestSigner::with_keys(
        keys.clone(),
    ));
    let expected: Vec<String> = (0..UNIQUE).map(|n| format!("{n:064x}")).collect();
    let tags: Vec<Tag> = (0..UNIQUE * REPEATS)
        .map(|n| {
            let key = &expected[n % UNIQUE];
            let key = if (n / UNIQUE).is_multiple_of(2) {
                key.to_uppercase()
            } else {
                key.clone()
            };
            // Distinct hints keep repeated p values as separate real wire tags.
            Tag::parse(["p".to_string(), key, format!("wss://relay-{n}.example")]).unwrap()
        })
        .collect();
    let event = EventBuilder::new(Kind::ContactList, "")
        .tags(tags)
        .sign_with_keys(&keys)
        .unwrap();
    assert_eq!(event.tags.len(), UNIQUE * REPEATS);
    ctx.relay.publish(event).await.unwrap();
    let message = Envelope::new("identity.getFollows").with_id("follows");

    KEY_ALLOCATIONS.with(|count| count.set(Some(0)));
    let replies = identity::handle(&ctx, &message).await;
    let allocations = KEY_ALLOCATIONS.with(|count| count.replace(None).unwrap());

    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].id.as_deref(), Some("follows"));
    assert_eq!(
        replies[0].field("pubkeys"),
        Some(&serde_json::json!(expected))
    );
    println!(
        "64-byte allocations={allocations}; tags={}; unique={UNIQUE}",
        UNIQUE * REPEATS
    );
    // MemRelay must clone each source tag once. Beyond that, allow one owned
    // string per unique output plus small fixed bookkeeping, never per duplicate.
    assert!(
        allocations <= UNIQUE * REPEATS + UNIQUE + 8,
        "identity normalization/dedup allocated per input tag: {allocations}"
    );
}

/// Compatibility coverage, not new validation: the old handler accepts any
/// 64-byte p value, normalizes ASCII only, and preserves first-seen order.
#[tokio::test]
async fn follows_and_mutes_preserve_tag_acceptance_and_order() {
    let nonhex = "Z".repeat(64);
    let unicode = format!("{}A", "ÉA".repeat(21));
    assert_eq!(unicode.len(), 64);
    let expected = serde_json::json!([
        nonhex.to_ascii_lowercase(),
        unicode.to_ascii_lowercase(),
        "a".repeat(64),
    ]);
    for (kind, action) in [
        (Kind::ContactList, "identity.getFollows"),
        (Kind::MuteList, "identity.getMutes"),
    ] {
        let (mut ctx, _) = test_context();
        let keys = nostr::Keys::generate();
        ctx.signer = std::sync::Arc::new(myco_napplet_runtime::testing::TestSigner::with_keys(
            keys.clone(),
        ));
        let tags = [
            vec!["p".into(), nonhex.clone(), "first".into()],
            vec!["p".into(), unicode.clone()],
            vec!["p".into(), "A".repeat(64)],
            vec!["p".into(), nonhex.to_ascii_lowercase(), "duplicate".into()],
            vec!["p".into(), unicode.to_ascii_lowercase(), "duplicate".into()],
            vec!["p".into(), "a".repeat(64), "duplicate".into()],
            vec!["p".into(), "a".repeat(63)],
            vec!["p".into(), "b".repeat(65)],
            vec!["P".into(), "c".repeat(64)],
            vec!["e".into(), "d".repeat(64)],
            vec!["p".into()],
        ]
        .into_iter()
        .map(|tag: Vec<String>| Tag::parse(tag).unwrap());
        let event = EventBuilder::new(kind, "ignored")
            .tags(tags)
            .sign_with_keys(&keys)
            .unwrap();
        ctx.relay.publish(event).await.unwrap();
        let message = Envelope::new(action).with_id("compatibility");
        let replies = identity::handle(&ctx, &message).await;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].id.as_deref(), Some("compatibility"));
        assert_eq!(replies[0].field("pubkeys"), Some(&expected), "{action}");
    }
}
