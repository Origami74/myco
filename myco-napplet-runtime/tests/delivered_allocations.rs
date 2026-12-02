//! Allocation regression checks for recording deliveries into existing filters.
use myco_napplet_runtime::delivered::Delivered;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountingAllocator;

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn record_allocation() {
    if TRACKING.try_with(Cell::get).unwrap_or(false) {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    }
}

// SAFETY: all operations delegate unchanged to System; counters are thread-local
// and do not allocate. Tracking excludes harness setup and other test threads.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_allocation();
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn recording_events_and_blobs_in_existing_filters_does_not_allocate() {
    let mut ledger = Delivered::default();
    // Filter construction and scalable-chain growth legitimately allocate.
    ledger.record_event(&[0; 32]);
    ledger.record_blob(&[0; 32]);
    ALLOCATIONS.set(0);
    TRACKING.set(true);
    for n in 1u64..512 {
        let mut id = [0; 32];
        id[..8].copy_from_slice(&n.to_le_bytes());
        ledger.record_event(&id);
        ledger.record_blob(&id);
    }
    TRACKING.set(false);
    assert_eq!(
        ALLOCATIONS.get(),
        0,
        "recording into existing filters allocated"
    );
    for n in 0u64..512 {
        let mut id = [0; 32];
        id[..8].copy_from_slice(&n.to_le_bytes());
        assert!(ledger.has_event(&id), "lost event {n}");
        assert!(ledger.has_blob(&id), "lost blob {n}");
    }
}
