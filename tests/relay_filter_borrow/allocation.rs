use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountingAllocator;
thread_local! {
    static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}
fn count(bytes: usize) {
    let _ = BYTES.try_with(|total| {
        if let Some(previous) = total.get() {
            total.set(Some(previous + bytes));
        }
    });
}
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn measured(message: &super::Envelope) -> usize {
    BYTES.with(|bytes| bytes.set(Some(0)));
    let result = super::filters_from(std::hint::black_box(message));
    let bytes = BYTES.with(|bytes| bytes.replace(None).unwrap());
    assert!(result.is_ok());
    let _ = std::hint::black_box(result);
    bytes
}

#[test]
fn ignored_filter_strings_do_not_scale_temporary_allocation_bytes() {
    use serde_json::json;
    let mut observations = Vec::new();
    for array in [false, true] {
        // All JSON construction, including the large string, is outside measurement.
        let fixture = |size| {
            let filter = json!({"kinds": [1], "ignored": "x".repeat(size)});
            super::Envelope::new("relay.query").with_field(
                "filters",
                if array {
                    json!([filter, {"limit": 2}])
                } else {
                    filter
                },
            )
        };
        let short = fixture(8);
        let large = fixture(256 * 1024);
        measured(&short); // Warm up before either observation.
        let short_bytes = measured(&short);
        let large_bytes = measured(&large);
        println!("array={array} short_bytes={short_bytes} large_bytes={large_bytes}");
        observations.push((array, short_bytes, large_bytes));
    }
    for (array, short, large) in observations {
        assert!(
            large <= short + 1024,
            "ignored string was copied: array={array}, short={short}, large={large}"
        );
    }
}
