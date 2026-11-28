//! Resource regression for the public index-only lookup path.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_cache::blobs::BlobCache;
use nsite_deck::seams::BlobStore;

struct CountingAllocator;

thread_local! {
    // Count only this thread and only the measured synchronous call.
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static BYTES: Cell<usize> = const { Cell::new(0) };
}

fn record(size: usize) {
    if MEASURING.try_with(Cell::get).unwrap_or(false) {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        BYTES.with(|n| n.set(n.get() + size));
    }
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

fn measured_contains(cache: &BlobCache, hash: &str) -> (bool, usize, usize) {
    ALLOCATIONS.with(|n| n.set(0));
    BYTES.with(|n| n.set(0));
    MEASURING.with(|flag| flag.set(true));
    let found = std::hint::black_box(cache.contains(std::hint::black_box(hash)));
    MEASURING.with(|flag| flag.set(false));
    (found, ALLOCATIONS.with(Cell::get), BYTES.with(Cell::get))
}

#[tokio::test(flavor = "current_thread")]
async fn index_lookups_do_not_allocate_for_hash_parsing() {
    let cache = BlobCache::scratch(8_000);
    let present = cache.put(b"allocation regression fixture").await.unwrap();
    let upper = present.to_ascii_uppercase();
    let mixed: String = present
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if i % 2 == 0 {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect();
    let absent = "0".repeat(64);
    let invalid = "g".repeat(64);
    let short = "a".repeat(63);
    let long = "a".repeat(65);
    let unicode = "é".repeat(32);
    let prefixed = format!("0x{present}");
    let cases = [
        ("lowercase hit", present.as_str(), true),
        ("uppercase hit", upper.as_str(), true),
        ("mixed-case hit", mixed.as_str(), true),
        ("valid miss", absent.as_str(), false),
        ("non-hex", invalid.as_str(), false),
        ("short", short.as_str(), false),
        ("long", long.as_str(), false),
        ("unicode", unicode.as_str(), false),
        ("empty", "", false),
        ("prefixed", prefixed.as_str(), false),
    ];
    let mut total = 0;
    for (label, hash, expected) in cases {
        let (found, allocations, bytes) = measured_contains(&cache, hash);
        assert_eq!(found, expected, "{label}: lookup semantics changed");
        eprintln!("{label}: allocations={allocations}, requested_bytes={bytes}");
        total += allocations;
    }
    assert_eq!(total, 0, "index-only lookups must not allocate");
}
