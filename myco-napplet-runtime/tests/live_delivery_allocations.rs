//! Count only allocations on the synchronous delivery thread, not the test runner.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_napplet_runtime::nap::deliveries_for;
use myco_napplet_runtime::session::{NappletIdentity, Session};
use nostr::{Event, Filter, JsonUtil, Kind};

struct CountingAllocator;
thread_local! {
    static COUNT: Cell<Option<usize>> = const { Cell::new(None) };
}

fn record_allocation() {
    let _ = COUNT.try_with(|count| {
        if let Some(n) = count.get() {
            count.set(Some(n + 1));
        }
    });
}

// The wrapper forwards every allocation to System with the original layout.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_allocation();
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn event(id: u8) -> Event {
    // Delivery receives already accepted events; no signing or verification is needed here.
    Event::from_json(format!(
        r#"{{"id":"{id:02x}{zeros}","pubkey":"79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","created_at":1,"kind":1,"tags":[],"content":"live","sig":"{sig}"}}"#,
        zeros = "00".repeat(31),
        sig = "00".repeat(64),
    ))
    .unwrap()
}

#[test]
fn duplicate_live_deliveries_allocate_nothing() {
    let mut session = Session::new(NappletIdentity::new("test", "hash"), ["relay", "outbox"]);
    for domain in ["relay", "outbox"] {
        for sub_id in ["shared", "second"] {
            session
                .subscribe_in(domain, sub_id, vec![Filter::new().kind(Kind::TextNote)])
                .unwrap();
        }
    }
    let first = event(1);
    assert!(
        deliveries_for(&session, &first).is_empty(),
        "handshake gates delivery"
    );
    session.on_ready();
    let frames = deliveries_for(&session, &first);
    assert_eq!(frames.len(), 4);
    assert_eq!(frames[0].fields["subId"], "second");
    assert_eq!(frames[1].fields["subId"], "shared");
    assert!(session.was_delivered(&first.id));

    COUNT.with(|count| count.set(Some(0)));
    for _ in 0..32 {
        assert!(deliveries_for(&session, &first).is_empty());
    }
    let allocations = COUNT.with(|count| count.replace(None).unwrap());
    assert_eq!(
        allocations, 0,
        "duplicate matching deliveries must not allocate"
    );

    let fresh = event(2);
    session.set_granted(["relay"]);
    assert_eq!(deliveries_for(&session, &fresh).len(), 2);
    session.set_granted(["relay", "outbox"]);
    assert_eq!(
        deliveries_for(&session, &fresh).len(),
        2,
        "revoked domain did not consume dedup state"
    );
    session
        .subscribe_in("relay", "shared", vec![Filter::new()])
        .unwrap();
    assert_eq!(
        deliveries_for(&session, &first).len(),
        1,
        "replacement resets only its generation"
    );
    session.unsubscribe_in("relay", "shared");
    assert!(deliveries_for(&session, &first).is_empty());
    session.end_subscriptions();
    assert!(deliveries_for(&session, &event(3)).is_empty());
}
