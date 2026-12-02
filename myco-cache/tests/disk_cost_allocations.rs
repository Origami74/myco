use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_cache::events::disk_cost;
use nostr::{EventBuilder, JsonUtil, Keys, Tag, Timestamp};

struct CountingAllocator;

thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

fn record(size: usize) {
    if MEASURING.try_with(Cell::get).unwrap_or(false) {
        let _ = LARGEST.try_with(|largest| largest.set(largest.get().max(size)));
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

#[test]
fn disk_cost_matches_json_bytes_across_content_and_tags() {
    let keys = Keys::generate();
    for content in ["", "ascii", "é🍄", "\"\\\n\r\t\0\u{001f}"] {
        for tags in [
            vec![],
            vec![Tag::parse(["t", "é🍄"]).unwrap()],
            vec![
                Tag::parse(["t", "quote\"\\\n"]).unwrap(),
                Tag::parse(["client", "not indexed"]).unwrap(),
                Tag::parse(["x"]).unwrap(),
                Tag::parse(["T", "upper case"]).unwrap(),
            ],
        ] {
            let event = EventBuilder::text_note(content)
                .tags(tags)
                .custom_created_at(Timestamp::from(1))
                .sign_with_keys(&keys)
                .unwrap();
            let indexed = event
                .tags
                .iter()
                .filter(|tag| {
                    let fields = tag.as_slice();
                    fields.len() >= 2 && fields[0].len() == 1
                })
                .count() as u64;
            assert_eq!(
                disk_cost(&event),
                1_536 + 2 * event.as_json().len() as u64 + 2_432 * indexed
            );
        }
    }
}

#[test]
fn disk_cost_does_not_allocate_a_serialized_payload() {
    let keys = Keys::generate();
    // Build/sign and calculate the reference outside the measured call. Include
    // escaping and Unicode so byte length cannot be replaced by character count.
    let content = "\"\\\n\t\0é🍄".repeat(100_000);
    let event = EventBuilder::text_note(content)
        .tags([
            Tag::parse(["p", &Keys::generate().public_key().to_hex()]).unwrap(),
            Tag::parse(["client", "quote\" and newline\n"]).unwrap(),
            Tag::parse(["x"]).unwrap(),
        ])
        .custom_created_at(Timestamp::from(1))
        .sign_with_keys(&keys)
        .unwrap();
    let expected = 1_536 + 2 * event.as_json().len() as u64 + 2_432;

    LARGEST.with(|value| value.set(0));
    MEASURING.with(|value| value.set(true));
    let actual = disk_cost(&event);
    MEASURING.with(|value| value.set(false));
    let largest = LARGEST.with(Cell::get);
    eprintln!("disk_cost largest allocation request: {largest} bytes");

    assert_eq!(
        actual, expected,
        "cache accounting must stay byte-for-byte equivalent"
    );
    assert!(
        largest < 4_096,
        "disk_cost allocated a payload-sized buffer: {largest} bytes"
    );
}
