//! Regression tests for the production expiry-log writer, also runnable with rustc --test.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::PathBuf;

struct CountingAllocator;
thread_local! {
    static MEASURE: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static BYTES: Cell<usize> = const { Cell::new(0) };
}
fn record(bytes: usize) {
    if MEASURE.try_with(Cell::get).unwrap_or(false) {
        ALLOCATIONS.with(|n| n.set(n.get() + 1));
        BYTES.with(|n| n.set(n.get() + bytes));
    }
}
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[path = "../src/expiry_log.rs"]
mod expiry_log;

const EXPIRING_LOG: &str = "expiring.log";
struct Fixture {
    dir: PathBuf,
    expiring: BTreeSet<(u64, [u8; 32])>,
}

impl Fixture {
    fn fixture(entries: BTreeSet<(u64, [u8; 32])>) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "myco-expiry-rewrite-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Self {
            dir,
            expiring: entries,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).unwrap();
    }
}

#[test]
fn rewrite_allocations_are_bounded_not_per_row() {
    for rows in [1u64, 4096] {
        let entries = (0..rows)
            .map(|n| {
                let mut id = [0; 32];
                id[24..].copy_from_slice(&n.to_be_bytes());
                (n, id)
            })
            .collect();
        let store = Fixture::fixture(entries);
        ALLOCATIONS.with(|n| n.set(0));
        BYTES.with(|n| n.set(0));
        MEASURE.with(|v| v.set(true));
        expiry_log::rewrite(&store.dir.join(EXPIRING_LOG), &store.expiring).unwrap();
        MEASURE.with(|v| v.set(false));
        let allocations = ALLOCATIONS.with(Cell::get);
        let bytes = BYTES.with(Cell::get);
        println!("rows={rows}, allocations={allocations}, allocated_bytes={bytes}");
        assert_eq!(
            std::fs::read_to_string(store.dir.join(EXPIRING_LOG))
                .unwrap()
                .lines()
                .count(),
            rows as usize
        );
        assert!(allocations <= 16 && bytes <= 32 * 1024,
            "rewrite must use bounded buffering, not per-row allocations: rows={rows}, allocations={allocations}, bytes={bytes}");
    }
}

#[test]
fn empty_rewrite_replaces_old_contents_with_empty_file() {
    let store = Fixture::fixture(BTreeSet::new());
    let path = store.dir.join(EXPIRING_LOG);
    std::fs::write(&path, b"old contents\n").unwrap();
    expiry_log::rewrite(&store.dir.join(EXPIRING_LOG), &store.expiring).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"");
    assert!(!path.with_extension("log.tmp").exists());
}

#[test]
fn format_preserves_leading_zeroes_max_timestamp_and_equal_expiry_order() {
    let mut mixed = [0u8; 32];
    for (i, byte) in mixed.iter_mut().enumerate() {
        *byte = i as u8;
    }
    // Insert out of order: the on-disk order must match the BTreeSet.
    let entries = [
        (u64::MAX, [255; 32]),
        (7, mixed),
        (7, [0; 32]),
        (0, [1; 32]),
    ]
    .into_iter()
    .collect();
    let store = Fixture::fixture(entries);
    expiry_log::rewrite(&store.dir.join(EXPIRING_LOG), &store.expiring).unwrap();
    assert_eq!(
        std::fs::read_to_string(store.dir.join(EXPIRING_LOG)).unwrap(),
        concat!(
        "0 0101010101010101010101010101010101010101010101010101010101010101\n",
        "7 0000000000000000000000000000000000000000000000000000000000000000\n",
        "7 000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\n",
        "18446744073709551615 ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\n"
    )
    );
}

#[test]
fn temporary_file_creation_failure_preserves_prior_log() {
    let store = Fixture::fixture([(7, [0; 32])].into_iter().collect());
    let path = store.dir.join(EXPIRING_LOG);
    std::fs::write(&path, b"prior log\n").unwrap();
    std::fs::create_dir(path.with_extension("log.tmp")).unwrap();
    assert!(expiry_log::rewrite(&path, &store.expiring).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"prior log\n");
}

#[cfg(target_os = "linux")]
#[test]
fn buffered_flush_failure_preserves_prior_log() {
    let store = Fixture::fixture([(7, [0; 32])].into_iter().collect());
    let path = store.dir.join(EXPIRING_LOG);
    std::fs::write(&path, b"prior log\n").unwrap();
    // One short row fits in BufWriter: ENOSPC is only observed on flush.
    std::os::unix::fs::symlink("/dev/full", path.with_extension("log.tmp")).unwrap();
    assert!(expiry_log::rewrite(&path, &store.expiring).is_err());
    assert!(
        !std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the failed buffered output must never be renamed over the prior log"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"prior log\n");
}
