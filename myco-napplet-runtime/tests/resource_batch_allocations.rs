//! Batch validation borrows request URLs; rejected requests never copy them.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_napplet_runtime::dispatch::dispatch;
use myco_napplet_runtime::nap::resource::MAX_URLS;
use myco_napplet_runtime::session::{NappletIdentity, Session};
use myco_napplet_runtime::testing::test_context_with_fetcher;
use myco_napplet_runtime::Envelope;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}
struct CountingAllocator;
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATED.try_with(|count| {
            if let Some(bytes) = count.get() {
                count.set(Some(bytes.saturating_add(layout.size())));
            }
        });
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let _ = ALLOCATED.try_with(|count| {
            if let Some(bytes) = count.get() {
                count.set(Some(bytes.saturating_add(size)));
            }
        });
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

async fn measured(action: &str, urls: serde_json::Value) -> (serde_json::Value, usize) {
    let (ctx, _fetcher) = test_context_with_fetcher();
    let mut session = Session::new(NappletIdentity::new("batch", "aggregate"), ["resource"]);
    session.on_ready();
    let request = Envelope::new(format!("resource.{action}"))
        .with_id("batch")
        .with_field("urls", urls);
    ALLOCATED.with(|count| count.set(Some(0)));
    let response = dispatch(&ctx, &mut session, &request).await;
    let allocated = ALLOCATED.with(|count| count.replace(None).unwrap());
    (
        serde_json::to_value(&response.envelopes()[0]).unwrap(),
        allocated,
    )
}

async fn accepted_batch_borrows_urls(action: &str) {
    // Distinct, long unsupported URLs exercise response ownership without
    // involving network, store copies, or scheme-specific parsing allocations.
    let urls: Vec<String> = (0..MAX_URLS)
        .map(|i| format!("unsupported:{i}:{}", "x".repeat(8192)))
        .collect();
    let payload_bytes: usize = urls.iter().map(String::len).sum();
    let (result, allocated) = measured(action, serde_json::json!(urls)).await;
    let items = result["items"].as_array().unwrap();
    assert_eq!(items.len(), MAX_URLS);
    for (item, url) in items.iter().zip(&urls) {
        assert_eq!(item["url"], *url);
        assert_eq!(item["error"], "unsupported-scheme");
        if action == "bytesMany" {
            assert_eq!(item["ok"], false);
        } else {
            assert_eq!(item["available"], "no");
        }
    }
    println!("accepted {action}: {allocated} allocation bytes, {payload_bytes} URL bytes");
    // Response construction must own URLs once. Allow fixed per-item
    // envelope overhead, but not an additional full request-side clone.
    assert!(
        allocated < payload_bytes + 131_072,
        "accepted {action} allocated {allocated} bytes for {payload_bytes} URL bytes"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn accepted_bytes_many_borrows_urls_in_order() {
    accepted_batch_borrows_urls("bytesMany").await;
}

#[tokio::test(flavor = "current_thread")]
async fn accepted_check_borrows_urls_in_order() {
    accepted_batch_borrows_urls("check").await;
}

#[tokio::test(flavor = "current_thread")]
async fn malformed_batches_preserve_type_error_precedence_without_copying() {
    for action in ["bytesMany", "check"] {
        for count in [MAX_URLS - 1, MAX_URLS + 1] {
            let mut urls =
                vec![serde_json::json!(format!("unsupported:{}", "x".repeat(8192))); count];
            // The bad value is last, even beyond the cap: scan the entire
            // batch before checking size, and never process a valid prefix.
            urls.push(serde_json::Value::Null);
            let (result, allocated) = measured(action, serde_json::json!(urls)).await;
            assert_eq!(result["error"], "invalid-request");
            assert_eq!(result["message"], "urls must be strings");
            assert!(result.get("items").is_none());
            println!("malformed {action} ({count} strings): {allocated} allocation bytes");
            assert!(
                allocated < 65_536,
                "malformed {action} allocated {allocated}"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn missing_empty_and_non_array_batches_keep_action_specific_errors() {
    for action in ["bytesMany", "check"] {
        for urls in [
            serde_json::Value::Null,
            serde_json::json!([]),
            serde_json::json!("not an array"),
        ] {
            let (result, _) = measured(action, urls).await;
            assert_eq!(result["error"], "invalid-request");
            assert_eq!(result["message"], format!("{action} needs urls"));
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn oversized_check_does_not_copy_rejected_urls() {
    let urls = vec![format!("unsupported:{}", "x".repeat(8192)); MAX_URLS + 1];
    let (result, allocated) = measured("check", serde_json::json!(urls)).await;
    assert_eq!(result["error"], "too-large");
    assert_eq!(result["message"], "at most 100 urls per request");
    println!("oversized check allocated {allocated} bytes");
    assert!(
        allocated < 65_536,
        "rejected batch allocated {allocated} bytes"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn oversized_bytes_many_does_not_copy_rejected_urls() {
    let urls = vec![format!("unsupported:{}", "x".repeat(8192)); MAX_URLS + 1];
    let (result, allocated) = measured("bytesMany", serde_json::json!(urls)).await;
    assert_eq!(result["error"], "too-large");
    assert_eq!(result["message"], "at most 100 urls per request");
    println!("oversized bytesMany allocated {allocated} bytes");
    assert!(
        allocated < 65_536,
        "rejected batch allocated {allocated} bytes"
    );
}
