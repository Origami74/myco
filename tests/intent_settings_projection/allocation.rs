use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;
thread_local! {
    static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

// Only this test thread's allocations during the projection are measured.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = BYTES.try_with(|bytes| {
            if let Some(n) = bytes.get() {
                bytes.set(Some(n.saturating_add(layout.size())));
            }
        });
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let _ = BYTES.try_with(|bytes| {
            if let Some(n) = bytes.get() {
                bytes.set(Some(n.saturating_add(size)));
            }
        });
        unsafe { System.realloc(ptr, layout, size) }
    }
}

struct Measurement;

impl Drop for Measurement {
    fn drop(&mut self) {
        let _ = BYTES.try_with(|bytes| bytes.set(None));
    }
}

fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
    BYTES.with(|bytes| bytes.set(Some(0)));
    let guard = Measurement;
    let result = f();
    let bytes = BYTES.with(|bytes| bytes.get().unwrap());
    drop(guard);
    (result, bytes)
}

#[test]
fn settings_projection_measurement_resets_after_panic() {
    let result = std::panic::catch_unwind(|| measure(|| panic!("measurement probe")));
    assert!(result.is_err());
    assert_eq!(BYTES.with(Cell::get), None);
}

#[test]
fn settings_projection_ignores_unused_metadata_allocations() {
    use super::*;
    let mut item: LibraryItem = serde_json::from_value(serde_json::json!({
        "authorNpub": "invalid-author", "dTag": "app", "title": "App",
        "urlHost": "", "pinned": true, "addedAt": 0, "kind": "napplet",
        "archetypes": [{"slug": "profile", "convention": "napplet:profile/open"}]
    }))
    .unwrap();
    let defaults = BTreeMap::new();
    let (small_rows, small_bytes) =
        measure(|| archetype_views(std::slice::from_ref(&item), &defaults));
    let role = &mut item.archetypes.as_mut().unwrap()[0];
    role.convention = "x".repeat(128 * 1024);
    role.params = vec!["p".repeat(128 * 1024); 8];
    let (large_rows, large_bytes) = measure(|| archetype_views(&[item], &defaults));
    assert_eq!(small_rows, large_rows);
    println!("small_metadata_bytes={small_bytes}, large_metadata_bytes={large_bytes}");
    assert_eq!(
        small_bytes, large_bytes,
        "unused contract metadata must not be cloned or parsed"
    );
}
