//! Allocation regression for aggregate hashing; fixtures are outside measurement.
use nsite_deck::aggregate::{compute_aggregate_hash, PathEntry};
use sha2::{Digest, Sha256};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static CALLS: Cell<usize> = const { Cell::new(0) };
    static BYTES: Cell<usize> = const { Cell::new(0) };
}
struct Counting;
fn record(size: usize) {
    let _ = ENABLED.try_with(|enabled| {
        if enabled.get() {
            let _ = CALLS.try_with(|calls| calls.set(calls.get() + 1));
            let _ = BYTES.try_with(|bytes| bytes.set(bytes.get() + size));
        }
    });
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        System.realloc(ptr, layout, size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn measure(f: impl FnOnce() -> String) -> ((usize, usize), String) {
    CALLS.with(|c| c.set(0));
    BYTES.with(|c| c.set(0));
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ENABLED.with(|e| e.set(self.0));
        }
    }
    let guard = Restore(ENABLED.with(|e| e.replace(true)));
    let output = f();
    drop(guard);
    ((CALLS.with(Cell::get), BYTES.with(Cell::get)), output)
}

// Oracle retains precisely the original sorted-line serialization, but feeds
// each line directly to SHA-256 instead of materializing their concatenation.
fn streamed_reference(entries: &[PathEntry]) -> String {
    let mut lines: Vec<String> = entries
        .iter()
        .map(|e| format!("{} {}\n", e.sha256, e.path))
        .collect();
    lines.sort();
    let mut digest = Sha256::new();
    for line in &lines {
        digest.update(line.as_bytes());
    }
    hex::encode(digest.finalize())
}

#[test]
fn aggregate_does_not_allocate_a_concatenated_copy() {
    for count in [64, 1] {
        let entries: Vec<PathEntry> = (0..count)
            .map(|i| PathEntry {
                path: format!("/{i}/{}", "p".repeat(1024)),
                sha256: "ab".repeat(32),
            })
            .collect();
        let (expected_work, expected) = measure(|| streamed_reference(&entries));
        let (actual_work, actual) = measure(|| compute_aggregate_hash(&entries));
        eprintln!("entries={count}: actual={actual_work:?}, streaming={expected_work:?}");
        assert_eq!(actual, expected);
        assert_eq!(
            actual_work, expected_work,
            "must not allocate the concatenated byte buffer"
        );
    }
}

#[test]
fn aggregate_preserves_verbatim_sorted_line_serialization() {
    // Include duplicate lines, Unicode, variable-length hashes, prefixes,
    // whitespace/newlines, and empty fields. Public API hashes verbatim values.
    let entries: Vec<PathEntry> = [
        ("/\u{e000}", "a"),
        ("/\u{1f600}", "a"),
        ("/x\ny", "A B"),
        ("/same", "ab"),
        ("/same", "ab"),
        ("", ""),
        ("/a", "a "),
    ]
    .into_iter()
    .map(|(path, sha256)| PathEntry {
        path: path.into(),
        sha256: sha256.into(),
    })
    .collect();
    for fixture in [vec![], entries.clone(), entries.into_iter().rev().collect()] {
        let mut lines: Vec<String> = fixture
            .iter()
            .map(|e| format!("{} {}\n", e.sha256, e.path))
            .collect();
        lines.sort();
        let pristine = hex::encode(Sha256::digest(lines.concat().as_bytes()));
        assert_eq!(compute_aggregate_hash(&fixture), pristine);
    }
}
