//! Allocation budget and value-snapshot contracts for the actual runtime Session.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

use myco_napplet_runtime::session::{MAX_INC_TOPICS, MAX_SUBSCRIPTIONS};
use myco_napplet_runtime::{NappletIdentity, Session};
use nostr::Filter;

struct CountingAllocator;
thread_local! {
    static COUNT: Cell<Option<usize>> = const { Cell::new(None) };
}

fn count_allocation() {
    let _ = COUNT.try_with(|count| {
        if let Some(n) = count.get() {
            count.set(Some(n + 1));
        }
    });
}

// Only this test thread's explicitly enabled measurement counts allocations.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count_allocation();
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn session() -> Session {
    Session::with_implemented(
        NappletIdentity {
            d_tag: "chat".into(),
            identity_hash: "artifact-hash".into(),
            author: "manifest-author".into(),
        },
        ["inc", "relay", "future"],
        ["inc", "relay", "theme"],
    )
}

#[test]
fn populated_session_clone_allocates_nothing() {
    let mut live = session();
    live.on_ready();
    for i in 0..MAX_INC_TOPICS {
        live.subscribe_topic(format!("topic-{i}")).unwrap();
    }
    live.subscribe("feed", vec![Filter::new()]).unwrap();
    COUNT.with(|count| count.set(Some(0)));
    let snapshot = black_box(black_box(&live).clone());
    let allocations = COUNT.with(|count| count.replace(None).unwrap());
    assert_eq!(snapshot.identity(), live.identity());
    assert_eq!(snapshot.inc_topics(), live.inc_topics());
    assert_eq!(
        allocations, 0,
        "actual populated Session::clone allocation budget"
    );
}

#[test]
fn grants_are_replaced_without_changing_older_or_newer_snapshots() {
    let mut live = session();
    assert!(!live.may_service("inc"));
    live.on_ready();
    let mut old = live.clone();
    live.set_granted(["theme"]);
    let new = live.clone();
    assert!(old.may_service("inc"));
    assert!(!live.may_service("inc"));
    assert!(new.may_service("theme"));
    assert_eq!(live.granted(), ["theme"]);
    assert_eq!(old.granted(), ["future", "inc", "relay"]);
    old.set_granted(["relay"]);
    assert_eq!(new.granted(), ["theme"]);
    assert_eq!(live.granted(), ["theme"]);
    for s in [&live, &old, &new] {
        assert_eq!(s.available_domains(), ["inc", "relay", "shell", "theme"]);
        assert!(s.implements("theme"));
        assert!(s.offers("shell"));
        assert!(!s.implements("shell"));
        assert!(s.may_service("shell"));
        assert!(!s.offers("future"));
        assert!(!s.may_service("future"));
        assert_eq!(s.identity().author, "manifest-author");
    }
}

#[test]
fn topic_mutations_are_isolated_in_both_directions_at_the_limit() {
    let mut live = session();
    for i in 0..MAX_INC_TOPICS {
        live.subscribe_topic(format!("topic-{i}")).unwrap();
    }
    assert!(!live.listens_on("topic-0"));
    live.on_ready();
    let mut snapshot = live.clone();
    live.subscribe_topic("topic-0").unwrap();
    assert!(live.subscribe_topic("overflow").is_err());
    live.unsubscribe_topic("missing");
    live.unsubscribe_topic("topic-0");
    live.subscribe_topic("live-only").unwrap();
    assert!(snapshot.listens_on("topic-0"));
    assert!(!snapshot.listens_on("live-only"));
    snapshot.unsubscribe_topic("topic-1");
    snapshot.subscribe_topic("snapshot-only").unwrap();
    assert!(live.listens_on("topic-1"));
    assert!(!live.listens_on("snapshot-only"));
    assert_eq!(live.inc_topics().len(), MAX_INC_TOPICS);
    assert_eq!(snapshot.inc_topics().len(), MAX_INC_TOPICS);
    live.set_granted(["relay"]);
    assert!(!live.listens_on("live-only"));
    assert!(snapshot.listens_on("snapshot-only"));
}

#[test]
fn subscription_owners_and_generation_cancellation_keep_their_lifetimes() {
    let mut live = session();
    for i in 0..MAX_SUBSCRIPTIONS {
        live.subscribe(format!("feed-{i}"), vec![Filter::new()])
            .unwrap();
    }
    assert!(live.subscribe("overflow", vec![]).is_err());
    let snapshot = live.clone();
    let work = live.work();
    let old_work = live.sub_work("relay", "feed-0");
    let old_handle = snapshot.subscription_handle("relay", "feed-0");
    live.subscribe("feed-0", vec![]).unwrap();
    assert!(old_handle.is_closed());
    // A replaced subscription's work ends even while a snapshot holds it:
    // nothing would ever read its results, so it must not keep pulling.
    assert!(
        old_work.is_cancelled(),
        "replaced subscription work ends despite the snapshot"
    );
    let new_handle = live.subscription_handle("relay", "feed-0");
    let new_work = live.sub_work("relay", "feed-0");
    live.unsubscribe("feed-0");
    assert!(new_handle.is_closed());
    assert!(new_work.is_cancelled());
    assert_eq!(snapshot.subscription_count(), MAX_SUBSCRIPTIONS);
    drop(live);
    assert!(!work.is_cancelled());
    drop(snapshot);
    assert!(old_work.is_cancelled());
    assert!(work.is_cancelled());
}
