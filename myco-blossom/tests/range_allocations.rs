//! Counts allocations only on this test thread, around the real file read.
use myco_blossom::FsBlobStore;
use nsite_deck::seams::BlobStore;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountAlloc;
thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}
unsafe impl GlobalAlloc for CountAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ACTIVE.with(|active| {
            if active.get() {
                LARGEST.with(|n| n.set(n.get().max(layout.size())));
            }
        });
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        ACTIVE.with(|active| {
            if active.get() {
                LARGEST.with(|n| n.set(n.get().max(size)));
            }
        });
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOC: CountAlloc = CountAlloc;

#[tokio::test]
async fn small_file_range_has_no_whole_blob_allocation() {
    let dir = std::env::temp_dir().join(format!("myco-range-alloc-{}", std::process::id()));
    let store = FsBlobStore::open(&dir).unwrap();
    let bytes: Vec<u8> = (0..1_000_000).map(|i| (i % 251) as u8).collect();
    let hash = store.put(&bytes).await.unwrap();
    LARGEST.with(|n| n.set(0));
    ACTIVE.with(|a| a.set(true));
    let got = store.get_range(&hash, 90_000, 13).await.unwrap().unwrap();
    ACTIVE.with(|a| a.set(false));
    let largest = LARGEST.with(Cell::get);
    assert_eq!(got, bytes[90_000..90_013]);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        largest < 4096,
        "range read allocated {largest} bytes at once for a 13-byte request"
    );
}
