//! Focused unit tests, included by nap::encrypted (also runnable in an exact-source harness).
use super::looks_like_nip44;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;

pub(crate) struct CountingAllocator;
thread_local! {
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

fn record_allocation() {
    let _ = ALLOCATIONS.try_with(|count| {
        if let Some(value) = count.get() {
            count.set(Some(value + 1));
        }
    });
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { crate::nap::intent::tests::TEST_ALLOCATOR.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        unsafe { crate::nap::intent::tests::TEST_ALLOCATOR.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_allocation();
        unsafe { crate::nap::intent::tests::TEST_ALLOCATOR.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { crate::nap::intent::tests::TEST_ALLOCATOR.dealloc(ptr, layout) }
    }
}

pub(crate) static ALLOCATOR: CountingAllocator = CountingAllocator;

// The pre-optimization gate is the behavioral oracle, including its cheap guards.
fn original_shape_gate(content: &str) -> bool {
    if content.len() < 132 || content.starts_with('#') {
        return false;
    }
    match STANDARD.decode(content) {
        Ok(bytes) => bytes.len() >= 99 && bytes[0] == 2,
        Err(_) => false,
    }
}

fn compare(content: &str) {
    assert_eq!(
        looks_like_nip44(content),
        original_shape_gate(content),
        "input: {content:?}"
    );
}

#[test]
fn differential_lengths_versions_and_truncations() {
    let mut cases = 0;
    for len in 0..=4096 {
        let mut bytes: Vec<u8> = (0..len).map(|i| (i * 73 + 19) as u8).collect();
        for version in [0, 1, 2, 3, 255] {
            if let Some(first) = bytes.first_mut() {
                *first = version;
            }
            let encoded = STANDARD.encode(&bytes);
            compare(&encoded);
            cases += 1;
            for remove in 1..=4.min(encoded.len()) {
                compare(&encoded[..encoded.len() - remove]);
                cases += 1;
            }
        }
    }
    println!("length/version/truncation differential cases: {cases}");
}

#[test]
fn differential_mutations_at_chunk_and_padding_boundaries() {
    let mut cases = 0;
    for len in [
        99, 100, 101, 102, 766, 767, 768, 769, 770, 1534, 1535, 1536, 1537, 3073,
    ] {
        let mut bytes = vec![0x55; len];
        bytes[0] = 2;
        let encoded = STANDARD.encode(bytes);
        let mut positions = vec![0, 1, 2, 3, 127, 128, 129, 130, 131];
        for boundary in [1024usize, 2048, 4096, encoded.len()] {
            for before in 1..=4 {
                if boundary >= before && boundary - before < encoded.len() {
                    positions.push(boundary - before);
                }
            }
            if boundary < encoded.len() {
                positions.push(boundary);
            }
        }
        positions.sort_unstable();
        positions.dedup();
        for position in positions {
            for replacement in 0u8..=127 {
                let mut mutated = encoded.as_bytes().to_vec();
                mutated[position] = replacement;
                compare(std::str::from_utf8(&mutated).unwrap());
                cases += 1;
            }
        }
        // A correctly padded chunk must not be accepted inside a larger payload.
        for split in [132, 1024, 2048] {
            if split <= encoded.len() {
                let mut interior_padding = encoded.clone();
                interior_padding.replace_range(split - 2..split, "==");
                interior_padding.push_str("AAAA");
                compare(&interior_padding);
                cases += 1;
            }
        }
        for suffix in ["=", "==", "===", "AAAA", "\n", "\r\n", " ", "é", "💜", "-_"] {
            compare(&format!("{encoded}{suffix}"));
            cases += 1;
        }
    }
    println!("boundary/padding/mutation differential cases: {cases}");
}

#[test]
fn differential_arbitrary_text_with_candidate_prefix() {
    let mut state = 0x1234_5678u64;
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/= \n\r\t!#-_";
    for case in 0..10_000 {
        let len = 128 + case % 2200;
        let mut bytes = vec![b'A'; len];
        // Exercise deep scanning, not merely wrong-version early rejection.
        bytes[1] = b'g';
        for byte in &mut bytes[2..] {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = alphabet[state as usize % alphabet.len()];
        }
        compare(std::str::from_utf8(&bytes).unwrap());
    }
    println!("arbitrary-text differential cases: 10000");
}

#[test]
fn shape_gate_allocates_nothing() {
    let mut payload = vec![0x55; 1024 * 1024];
    payload[0] = 2;
    let valid = STANDARD.encode(&payload);
    let mut bad_tail = valid.clone();
    bad_tail.replace_range(bad_tail.len() - 1.., "!");
    let plaintext = "not a base64 payload ".repeat(65536);
    for (input, expected) in [(&valid, true), (&bad_tail, false), (&plaintext, false)] {
        ALLOCATIONS.with(|count| count.set(Some(0)));
        let result = std::hint::black_box(looks_like_nip44(std::hint::black_box(input)));
        let allocations = ALLOCATIONS.with(|count| count.replace(None).unwrap());
        assert_eq!(result, expected);
        assert_eq!(
            allocations,
            0,
            "shape gate must not allocate for {} bytes",
            input.len()
        );
    }
}
