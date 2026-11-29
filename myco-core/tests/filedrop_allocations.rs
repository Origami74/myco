//! Exact production-source allocation regression; no myco-core API changes.
#[path = "../src/neighbor/files/seal.rs"]
mod seal;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Default)]
struct Traffic {
    calls: usize,
    bytes: usize,
}
thread_local! {
    static TRAFFIC: Cell<Option<Traffic>> = const { Cell::new(None) };
}
struct Tracking;
fn record(bytes: usize) {
    let _ = TRAFFIC.try_with(|slot| {
        if let Some(mut traffic) = slot.get() {
            traffic.calls += 1;
            traffic.bytes += bytes;
            slot.set(Some(traffic));
        }
    });
}
// SAFETY: all allocation operations delegate unchanged to System; accounting
// uses allocation-free thread-local cells and never touches allocated memory.
unsafe impl GlobalAlloc for Tracking {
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
static ALLOCATOR: Tracking = Tracking;

fn measured<T>(f: impl FnOnce() -> T) -> (T, Traffic) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TRAFFIC.with(|slot| slot.set(None));
        }
    }
    TRAFFIC.with(|slot| {
        assert!(slot.get().is_none());
        slot.set(Some(Traffic::default()));
    });
    let reset = Reset;
    let result = f();
    let traffic = TRAFFIC.with(|slot| slot.get().unwrap());
    drop(reset);
    (result, traffic)
}

#[test]
fn sealing_allocates_only_the_envelope() {
    let key = [7; seal::KEY_BYTES];
    let mut failures = Vec::new();
    for size in [
        0,
        1,
        seal::CHUNK - 1,
        seal::CHUNK,
        seal::CHUNK + 1,
        3 * seal::CHUNK + 17,
    ] {
        let plain = vec![23; size];
        let original = plain.clone();
        let (sealed, traffic) = measured(|| seal::seal(&plain, &key));
        println!(
            "seal size={size} calls={} requested_bytes={} envelope={}",
            traffic.calls,
            traffic.bytes,
            sealed.len()
        );
        assert_eq!(plain, original);
        assert_eq!(sealed.len(), seal::sealed_size(size));
        assert_eq!(seal::open(&sealed, &key).unwrap(), plain);
        if traffic.calls != 1 || traffic.bytes != sealed.len() {
            failures.push((size, traffic));
        }
    }
    assert!(
        failures.is_empty(),
        "one output allocation required: {failures:?}"
    );
}

#[test]
fn opening_allocates_only_the_output_buffer() {
    let key = [7; seal::KEY_BYTES];
    let mut failures = Vec::new();
    for size in [
        0,
        1,
        seal::CHUNK - 1,
        seal::CHUNK,
        seal::CHUNK + 1,
        3 * seal::CHUNK + 17,
    ] {
        let plain = vec![23; size];
        let sealed = seal::seal(&plain, &key);
        let original = sealed.clone();
        let budget = sealed.len() - seal::HEADER_BYTES;
        let (opened, traffic) = measured(|| seal::open(&sealed, &key));
        println!(
            "open size={size} calls={} requested_bytes={} budget={budget}",
            traffic.calls, traffic.bytes
        );
        assert_eq!(opened.unwrap(), plain);
        assert_eq!(sealed, original);
        if traffic.calls != 1 || traffic.bytes != budget {
            failures.push((size, traffic));
        }
    }
    assert!(
        failures.is_empty(),
        "one output allocation required: {failures:?}"
    );
}

#[test]
fn boundaries_round_trip_without_mutating_inputs() {
    let key = seal::new_key();
    for size in [
        0,
        1,
        seal::CHUNK - 1,
        seal::CHUNK,
        seal::CHUNK + 1,
        2 * seal::CHUNK,
        2 * seal::CHUNK + 1,
    ] {
        let plain: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
        let original = plain.clone();
        let sealed = seal::seal(&plain, &key);
        let saved = sealed.clone();
        assert_eq!(sealed.len(), seal::sealed_size(size));
        assert_eq!(&sealed[..6], seal::MAGIC);
        assert_eq!(&sealed[6..10], &(seal::CHUNK as u32).to_be_bytes());
        assert_eq!(seal::open(&sealed, &key), Some(original.clone()));
        assert_eq!(plain, original);
        assert_eq!(sealed, saved);
    }
}

#[test]
fn rejects_reordered_chunks_and_later_corruption_without_mutating_input() {
    let key = [9; seal::KEY_BYTES];
    let plain: Vec<_> = (0..3 * seal::CHUNK + 7).map(|i| (i % 251) as u8).collect();
    let sealed = seal::seal(&plain, &key);
    let piece = seal::CHUNK + seal::TAG_BYTES;
    let mut reordered = sealed.clone();
    let (first, rest) = reordered[seal::HEADER_BYTES..].split_at_mut(piece);
    first.swap_with_slice(&mut rest[..piece]);
    assert_eq!(seal::open(&reordered, &key), None);
    let mut damaged = sealed.clone();
    damaged[seal::HEADER_BYTES + 2 * piece - 1] ^= 1;
    let saved = damaged.clone();
    assert_eq!(seal::open(&damaged, &key), None);
    assert_eq!(damaged, saved);
    assert_eq!(seal::open(&sealed, &[10; seal::KEY_BYTES]), None);
}

#[test]
fn rejects_truncation_and_header_changes() {
    let key = [4; seal::KEY_BYTES];
    let sealed = seal::seal(&vec![3; seal::CHUNK + 31], &key);
    for end in [
        0,
        5,
        seal::HEADER_BYTES,
        seal::HEADER_BYTES + seal::TAG_BYTES - 1,
        seal::HEADER_BYTES + seal::CHUNK + seal::TAG_BYTES,
        sealed.len() - 1,
    ] {
        assert_eq!(seal::open(&sealed[..end], &key), None, "cut={end}");
    }
    // A single-chunk envelope keeps the same body partition when chunk size
    // increases: rejection therefore exercises header AAD, not repartitioning.
    let small = seal::seal(b"authenticated header", &key);
    for index in [0, 5, 9] {
        let mut changed = small.clone();
        changed[index] ^= 1;
        assert_eq!(seal::open(&changed, &key), None);
    }
    let mut zero_chunk = small;
    zero_chunk[6..10].fill(0);
    assert_eq!(seal::open(&zero_chunk, &key), None);
}
