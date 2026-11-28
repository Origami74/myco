//! A held JSON resource must not be parsed into a discarded JSON DOM merely
//! to decide whether its bytes are blocked SVG.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_napplet_runtime::dispatch::dispatch;
use myco_napplet_runtime::session::{NappletIdentity, Session};
use myco_napplet_runtime::testing::test_context_with_fetcher;
use myco_napplet_runtime::Envelope;

thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

// Count requests only on the current test's thread, never other tests or
// runtime workers. The counter is initialized before measurement begins.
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

#[tokio::test(flavor = "current_thread")]
async fn availability_preserves_the_full_sniffers_svg_policy() {
    let (ctx, _fetcher) = test_context_with_fetcher();
    let mut session = Session::new(NappletIdentity::new("pics", "aggregate"), ["resource"]);
    session.on_ready();
    let mut long_svg = b"<?xml version='1.0'?><!--".to_vec();
    long_svg.extend_from_slice(&vec![b'x'; 1_100]);
    long_svg.extend_from_slice(b"--><SvG/>");
    let cases: Vec<Vec<u8>> = vec![
        b"<SvG/>".to_vec(),
        long_svg,
        b"\xEF\xBB\xBF <HTML><svg/></HTML>".to_vec(),
        b"<?xml version='1.0'?><doc/>".to_vec(),
        b"\xff<svg/>".to_vec(),
        b"\x89PNG\r\n\x1a\n<svg/>".to_vec(),
        b"{\"text\":\"<svg/>\"}".to_vec(),
    ];
    for raw in cases {
        let blocked = myco_napplet_runtime::nap::resource::sniff_mime(&raw) == "image/svg+xml";
        let sha = ctx.blobs.put(&raw).await.unwrap();
        let request = Envelope::new("resource.check")
            .with_id("policy")
            .with_field("urls", vec![format!("blossom:sha256:{sha}")]);
        let response = dispatch(&ctx, &mut session, &request).await;
        let result = serde_json::to_value(&response.envelopes()[0]).unwrap();
        if blocked {
            assert_eq!(result["items"][0]["error"], "blocked-by-policy");
        } else {
            assert_eq!(result["items"][0]["available"], "yes");
            assert_eq!(result["items"][0]["size"], raw.len());
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn checking_held_json_does_not_allocate_a_json_tree() {
    let (ctx, _fetcher) = test_context_with_fetcher();
    let raw = format!(
        "[{}null]",
        "{\"name\":\"resource\",\"values\":[1,2,3]},".repeat(10_000)
    );
    let sha = ctx.blobs.put(raw.as_bytes()).await.unwrap();
    let mut session = Session::new(NappletIdentity::new("pics", "aggregate"), ["resource"]);
    session.on_ready();
    let request = Envelope::new("resource.check")
        .with_id("check-json")
        .with_field("urls", vec![format!("blossom:sha256:{sha}")]);

    ALLOCATED.with(|count| count.set(Some(0)));
    let response = dispatch(&ctx, &mut session, &request).await;
    let allocated = ALLOCATED.with(|count| count.replace(None).unwrap());

    assert_eq!(response.envelopes()[0].msg_type, "resource.check.result");
    let result = serde_json::to_value(&response.envelopes()[0]).unwrap();
    assert_eq!(result["items"][0]["available"], "yes");
    assert_eq!(result["items"][0]["size"], raw.len());
    // MemBlobs must still copy the held bytes once. Allow ample room for the
    // small request/result envelope, but not an object tree per JSON element.
    println!(
        "resource.check: {allocated} allocation bytes for {} held bytes",
        raw.len()
    );
    assert!(
        allocated < raw.len() * 2 + 65_536,
        "resource.check allocated {allocated} bytes for {} held bytes",
        raw.len()
    );
}
