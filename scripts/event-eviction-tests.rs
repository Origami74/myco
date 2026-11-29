// Included after exact production items by test-event-eviction.py, not a
// separately maintained implementation of Table::evict.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct CountingAllocator;
static COUNTING: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// Run serially: count only the eviction call, not fixture construction.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[test]
fn event_overflow_allocates_only_victim_keys() {
    let n = [1; 32];
    let mut table = Table::default();
    for i in 0..10_001 {
        table.insert(
            &format!("event-{i:05}"),
            n,
            Provenance {
                mine: i % 3 == 0,
                hops: 2,
            },
            0,
        );
    }
    let mut original = table.clone();
    let mut expected = table.clone();
    CALLS.store(0, Ordering::Relaxed);
    COUNTING.store(true, Ordering::Relaxed);
    let orphans = table.evict(
        n,
        Quota {
            events: 10_000,
            bytes: 1000,
        },
        false,
    );
    COUNTING.store(false, Ordering::Relaxed);
    let calls = CALLS.load(Ordering::Relaxed);
    println!(
        "eviction-only alloc/realloc calls={calls}; victims={}",
        orphans.len()
    );
    assert_eq!(orphans.len(), 1001);
    assert_eq!(table.usage[&n].events, 9000);
    let quota = Quota {
        events: 10_000,
        bytes: 1000,
    };
    assert_eq!(orphans, original.baseline_evict(n, quota, false));
    assert_eq!(orphans, oracle(&mut expected, n, quota, false));
    assert_eq!(table, original);
    assert_eq!(table, expected);
    assert!(
        calls < 2000,
        "eviction allocated {calls} times; survivors must not clone keys"
    );
}

// Independent oracle: recompute occupancy from held records, fully order the
// records, then rebuild scopes/accounting without calling production remove.
fn oracle(table: &mut Table, n: NeighborhoodId, quota: Quota, blobs: bool) -> Vec<String> {
    let mut records: Vec<_> = table
        .keys
        .iter()
        .filter(|(key, _)| is_blob(key) == blobs)
        .filter_map(|(key, ns)| ns.get(&n).map(|h| (h.mine, h.seq, key.clone(), h.bytes)))
        .collect();
    let mut occupied: u64 = if blobs {
        records.iter().map(|r| r.3).sum()
    } else {
        records.len() as u64
    };
    let limit = if blobs {
        quota.bytes
    } else {
        quota.events as u64
    };
    if occupied <= limit {
        return Vec::new();
    }
    records.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    let mut orphans = Vec::new();
    for (_, _, key, bytes) in records {
        if occupied <= limit / 10 * 9 {
            break;
        }
        occupied -= if blobs { bytes } else { 1 };
        let ns = table.keys.get_mut(&key).unwrap();
        ns.remove(&n);
        if ns.is_empty() {
            table.keys.remove(&key);
            orphans.push(key);
        }
    }
    // Preserve empty usage entries just as the real table does.
    for usage in table.usage.values_mut() {
        *usage = Usage::default();
    }
    for (key, ns) in &table.keys {
        for (n, h) in ns {
            let usage = table.usage.entry(*n).or_default();
            if is_blob(key) {
                usage.bytes += h.bytes;
            } else {
                usage.events += 1;
            }
        }
    }
    orphans
}

#[test]
fn differential_events_and_blobs_match_original_and_independent_oracle() {
    let mut cases = 0;
    for seed in 0..40_usize {
        let mut fixture = Table::default();
        for i in 0..(seed * 7 % 113) {
            for scope in 0..3 {
                if (i + scope + seed) % 4 == 0 {
                    continue;
                }
                let key = format!("{}key-{i:04}", if i % 3 == 0 { "blob:" } else { "" });
                let n = [scope as u8; 32];
                fixture.insert(
                    &key,
                    n,
                    Provenance {
                        mine: (i + seed) % 3 == 0,
                        hops: (i % 5) as u8,
                    },
                    (i * 17 % 31) as u64,
                );
                fixture.keys.get_mut(&key).unwrap().get_mut(&n).unwrap().seq = (i % 4) as u64;
                assert!(fixture.get(&key, n).is_some());
            }
        }
        for events in [0, 1, 9, 10, 11, 19, 20, 21, 1000] {
            for bytes in [0, 1, 9, 10, 11, 83, 10000] {
                for blobs in [false, true] {
                    let quota = Quota { events, bytes };
                    let mut actual = fixture.clone();
                    let mut original = fixture.clone();
                    let mut expected = fixture.clone();
                    for n in [[0; 32], [1; 32], [3; 32], [2; 32]] {
                        let a = actual.evict(n, quota, blobs);
                        let b = original.baseline_evict(n, quota, blobs);
                        let c = oracle(&mut expected, n, quota, blobs);
                        assert_eq!(
                            a, b,
                            "original: seed={seed}, quota={quota:?}, blobs={blobs}"
                        );
                        assert_eq!(a, c, "oracle: seed={seed}, quota={quota:?}, blobs={blobs}");
                        assert_eq!(actual, original);
                        assert_eq!(actual, expected);
                        cases += 1;
                    }
                }
            }
        }
    }
    println!("differential eviction comparisons={cases}");
}
