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
async fn cached_range_has_no_whole_blob_allocation() {
    use myco_cache::BlobCache;
    use nsite_deck::seams::BlobStore;
    let cache = BlobCache::scratch(16_000_000);
    let hash = cache.put(&vec![42; 1_000_000]).await.unwrap();
    LARGEST.with(|n| n.set(0));
    ACTIVE.with(|a| a.set(true));
    let got = cache.get_range(&hash, 500, 13).await.unwrap().unwrap();
    ACTIVE.with(|a| a.set(false));
    assert_eq!(got, vec![42; 13]);
    let largest = LARGEST.with(std::cell::Cell::get);
    assert!(
        largest < 4096,
        "cache range allocated {largest} bytes for a 13-byte request"
    );
}
