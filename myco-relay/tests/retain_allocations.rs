//! Retention needs IDs, not owned copies of the stored payloads.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashSet;

use myco_relay::RelayStore;
use nostr::{EventBuilder, Filter, Keys};
use nsite_deck::seams::RelayBackend;

struct CountingAllocator;
thread_local! {
    static TRACK: Cell<bool> = const { Cell::new(false) };
    static LARGE: Cell<usize> = const { Cell::new(0) };
}
const PAYLOAD: usize = 128 * 1024;

fn record(size: usize) {
    if size >= PAYLOAD && TRACK.try_with(Cell::get).unwrap_or(false) {
        let _ = LARGE.try_with(|count| count.set(count.get() + 1));
    }
}

// SAFETY: every operation delegates the unchanged allocation/layout to System;
// the thread-local counter does not allocate or retain pointers.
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

#[tokio::test(flavor = "current_thread")]
async fn retaining_large_events_does_not_copy_their_payloads() {
    let store = RelayStore::in_memory();
    let keys = Keys::generate();
    let body = "x".repeat(PAYLOAD);
    let mut keep = HashSet::new();
    for i in 0..16 {
        let event = EventBuilder::text_note(format!("{i}:{body}"))
            .sign_with_keys(&keys)
            .unwrap();
        keep.insert(event.id.to_bytes());
        assert!(store.admit_event(event).await.unwrap());
    }
    // Flush/mmap/store initialization and event construction are outside the
    // measurement. The real current-thread LMDB retention path is measured.
    LARGE.with(|count| count.set(0));
    TRACK.with(|enabled| enabled.set(true));
    store.retain_events(&keep).await;
    TRACK.with(|enabled| enabled.set(false));
    let allocations = LARGE.with(Cell::get);
    assert_eq!(
        allocations, 0,
        "retention allocated buffers at least as large as an event payload"
    );
    assert_eq!(store.count(), keep.len());
    let retained = store.query(&[Filter::new()]).await.unwrap();
    assert_eq!(retained.len(), keep.len());
    assert!(retained
        .iter()
        .all(|event| keep.contains(&event.id.to_bytes())));

    // Also exercise deletion, not just the all-kept fast path.
    let survivor = *keep.iter().next().unwrap();
    store.retain_events(&HashSet::from([survivor])).await;
    let retained = store.query(&[Filter::new()]).await.unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].id.to_bytes(), survivor);
    store.retain_events(&HashSet::new()).await;
    assert_eq!(store.count(), 0);
}
