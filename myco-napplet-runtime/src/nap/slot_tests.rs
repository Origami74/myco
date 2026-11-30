//! Allocation and compatibility checks for cross-lane winner selection.
use super::newest_per_slot;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;

pub(crate) struct CountingAllocator;
thread_local! {
    static ALLOCATED: Cell<Option<usize>> = const { Cell::new(None) };
}

fn record(bytes: usize) {
    let _ = ALLOCATED.try_with(|count| {
        if let Some(total) = count.get() {
            count.set(Some(total + bytes));
        }
    });
}

// Only the current test thread's measured section is counted. Other tests
// continue using System, without contaminating the allocation assertion.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { crate::nap::encrypted::shape_tests::ALLOCATOR.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { crate::nap::encrypted::shape_tests::ALLOCATOR.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { crate::nap::encrypted::shape_tests::ALLOCATOR.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { crate::nap::encrypted::shape_tests::ALLOCATOR.realloc(ptr, layout, size) }
    }
}

pub(crate) static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn slot_selection_preserves_slots_ties_duplicates_and_order() {
    let keys = [Keys::generate(), Keys::generate()];
    let mut input = Vec::new();
    for (author, key) in keys.iter().enumerate() {
        for kind in [0u16, 1, 20001, 35129, 35130] {
            for version in 0..6 {
                let mut builder = EventBuilder::new(
                    Kind::from(kind),
                    format!("author-{author}-kind-{kind}-version-{version}"),
                );
                // Missing and empty identifiers share a slot; non-addressable
                // kinds ignore d, while kind and author always separate slots.
                if version != 0 {
                    builder = builder.tags([Tag::identifier(if version < 3 { "" } else { "a" })]);
                }
                input.push(
                    builder
                        .custom_created_at(Timestamp::from(100 + version / 2))
                        .sign_with_keys(key)
                        .unwrap(),
                );
            }
        }
    }
    input.extend(input.clone());
    let same_slot = |a: &nostr::Event, b: &nostr::Event| {
        if a.kind.is_addressable() {
            a.kind == b.kind
                && a.pubkey == b.pubkey
                && a.tags.identifier().unwrap_or_default()
                    == b.tags.identifier().unwrap_or_default()
        } else if a.kind.is_replaceable() {
            a.kind == b.kind && a.pubkey == b.pubkey
        } else {
            a.id == b.id
        }
    };
    // Deliberately simple quadratic oracle, independent of the production
    // hash table and index bookkeeping.
    let mut expected: Vec<_> = input
        .iter()
        .filter(|event| {
            !input.iter().any(|other| {
                same_slot(event, other)
                    && (other.created_at, std::cmp::Reverse(other.id))
                        > (event.created_at, std::cmp::Reverse(event.id))
            })
        })
        .map(|event| (std::cmp::Reverse(event.created_at), event.id))
        .collect();
    expected.sort();
    expected.dedup();
    for rotation in 0..12 {
        input.rotate_left(rotation);
        input.reverse();
        let actual: Vec<_> = newest_per_slot(input.clone())
            .iter()
            .map(|event| (std::cmp::Reverse(event.created_at), event.id))
            .collect();
        assert_eq!(actual, expected, "input order {rotation}");
    }
    assert!(newest_per_slot(Vec::new()).is_empty());
}

#[test]
fn slot_selection_does_not_copy_addressable_identifiers() {
    let keys = Keys::generate();
    let identifier = "x".repeat(128 * 1024);
    let events: Vec<_> = (0..32)
        .map(|n| {
            EventBuilder::new(Kind::from(35129u16), "")
                .tags([Tag::identifier(&identifier)])
                .custom_created_at(Timestamp::from(n + 1))
                .sign_with_keys(&keys)
                .unwrap()
        })
        .collect();
    let newest = events.last().unwrap().id;
    // Warm the tag index, so the measurement isolates selection rather than
    // nostr's lazy tag parsing. The identifier itself already belongs to input.
    for event in &events {
        assert_eq!(event.tags.identifier(), Some(identifier.as_str()));
    }
    ALLOCATED.with(|count| count.set(Some(0)));
    let selected = newest_per_slot(events);
    let allocated = ALLOCATED.with(|count| count.replace(None).unwrap());
    eprintln!(
        "slot selection allocated {allocated} bytes for 32 versions with a 128KiB identifier"
    );
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id, newest);
    assert_eq!(
        selected.capacity(),
        selected.len(),
        "discarded versions must not leave a large output allocation"
    );
    assert!(
        allocated < identifier.len(),
        "selection allocated {allocated} bytes: identifiers must remain borrowed"
    );
}
