#![cfg(test)]
// Generated adapters retain the actor's owned inputs and let bindings.

mod protocol;

include!(concat!(env!("OUT_DIR"), "/outgoing.rs"));

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;
thread_local! {
    static WATCH: Cell<usize> = const { Cell::new(0) };
    static COPIES: Cell<usize> = const { Cell::new(0) };
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        WATCH.with(|watch| {
            if watch.get() == layout.size() {
                COPIES.with(|copies| copies.set(copies.get() + 1));
            }
        });
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        WATCH.with(|watch| {
            if watch.get() == size {
                COPIES.with(|copies| copies.set(copies.get() + 1));
            }
        });
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn payload_copies(size: usize, encode: impl FnOnce() -> String) -> (String, usize) {
    COPIES.with(|copies| copies.set(0));
    WATCH.with(|watch| watch.set(size));
    let frame = encode();
    WATCH.with(|watch| watch.set(0));
    (frame, COPIES.with(Cell::get))
}

fn event(content: &str) -> nostr::Event {
    let keys =
        nostr::Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
            .unwrap();
    nostr::EventBuilder::new(nostr::Kind::TextNote, content)
        .custom_created_at(nostr::Timestamp::from(1234))
        .tags([nostr::Tag::identifier("quote\"\\\n雪")])
        .sign_with_keys(&keys)
        .unwrap()
}

#[test]
fn close_does_not_allocate_a_dom_subscription_copy() {
    let sub = "q".repeat(65_543);
    let expected = serde_json::json!(["CLOSE", &sub]);
    let (frame, copies) = payload_copies(sub.len(), || close_frame(sub));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&frame).unwrap(),
        expected
    );
    println!("CLOSE payload-sized allocations: {copies}");
    assert_eq!(
        copies, 0,
        "outgoing CLOSE must not copy subscription into a JSON DOM"
    );
}

#[test]
fn req_does_not_allocate_a_dom_search_copy() {
    let search = "s".repeat(65_539);
    let filters = vec![nostr::Filter::new().search(&search)];
    let expected = serde_json::json!(["REQ", "q0", &filters[0]]);
    let (frame, copies) = payload_copies(search.len(), || query_frame("q0".into(), filters));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&frame).unwrap(),
        expected
    );
    println!("REQ payload-sized allocations: {copies}");
    assert_eq!(
        copies, 0,
        "outgoing REQ must not copy search into a JSON DOM"
    );
}

#[test]
fn event_does_not_allocate_a_dom_content_copy() {
    let content = "x".repeat(65_537);
    let event = Box::new(event(&content));
    let expected = serde_json::json!(["EVENT", &event]);
    let (frame, copies) = payload_copies(content.len(), || event_frame(event));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&frame).unwrap(),
        expected
    );
    println!("EVENT payload-sized allocations: {copies}");
    assert_eq!(
        copies, 0,
        "outgoing EVENT must not copy content into a JSON DOM"
    );
}
