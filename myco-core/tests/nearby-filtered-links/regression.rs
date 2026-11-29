use super::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountingAllocator;
thread_local! {
    static MEASURING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

fn record(bytes: usize) {
    if MEASURING.try_with(Cell::get).unwrap_or(false) {
        ALLOCATIONS.with(|count| {
            let (calls, total) = count.get();
            count.set((calls + 1, total + bytes));
        });
    }
}

// Test-only allocator: delegate all operations unchanged to System. TLS scopes
// accounting to the calling thread and excludes fixture/test-runner allocations.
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

fn measured<T>(f: impl FnOnce() -> T) -> (T, (usize, usize)) {
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            MEASURING.with(|flag| flag.set(false));
        }
    }
    ALLOCATIONS.with(|count| count.set((0, 0)));
    MEASURING.with(|flag| assert!(!flag.replace(true)));
    let stop = Stop;
    let result = f();
    drop(stop);
    (result, ALLOCATIONS.with(Cell::get))
}

fn fixture(count: usize, payload_bytes: usize) -> Links {
    let links = Links::open(Path::new("/nonexistent-nearby-filtered-links-regression"));
    let keys = Keys::generate();
    let event = EventBuilder::new(Kind::from(K_OFFER), "x".repeat(payload_bytes))
        .sign_with_keys(&keys)
        .unwrap();
    links.saved.lock().unwrap().links = (0..count)
        .map(|i| Link {
            id: format!("link-{i}"),
            secret: keys.secret_key().to_secret_hex(),
            peer: keys.public_key().to_hex(),
            neighborhoods: BTreeSet::new(),
            peer_offer: Some(event.clone()),
            name: Some("peer".into()),
            created: 1,
            pending: Vec::new(),
            ephemeral: None,
        })
        .collect();
    links
}

#[test]
fn mixed_snapshots_preserve_order_and_are_owned_after_unlock() {
    let links = fixture(5, 64);
    {
        let mut saved = links.saved.lock().unwrap();
        for index in [1, 3] {
            saved.links[index].ephemeral = Some(Ephemeral {
                device: "same-device".into(),
            });
        }
    }
    let mut snapshot = links.ephemeral();
    assert_eq!(
        snapshot.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
        ["link-1", "link-3"]
    );
    let mut first = links.ephemeral_with("same-device").unwrap();
    assert_eq!(first.id, "link-1");
    snapshot[0].peer_offer.as_mut().unwrap().content.clear();
    first.name = None;
    let mut saved = links.saved.try_lock().expect("owned results release mutex");
    assert_eq!(
        saved.links[1].peer_offer.as_ref().unwrap().content.len(),
        64
    );
    assert_eq!(saved.links[1].name.as_deref(), Some("peer"));
    saved.links.clear();
    drop(saved);
    assert_eq!(snapshot.len(), 2);
    assert!(links.ephemeral().is_empty());
    assert!(links.ephemeral_with("same-device").is_none());
}

#[test]
fn lookup_allocation_cost_is_independent_of_unrelated_offers() {
    let target = fixture(1, 32).saved.lock().unwrap().links[0].clone();
    let lookup = |count, bytes| {
        let links = fixture(count, bytes);
        {
            let mut saved = links.saved.lock().unwrap();
            for link in &mut saved.links {
                link.ephemeral = Some(Ephemeral {
                    device: "unrelated".into(),
                });
            }
            let mut permanent = target.clone();
            permanent.id = "permanent-same-peer".into();
            saved.links.push(permanent);
            let mut first = target.clone();
            first.id = "first-match".into();
            first.ephemeral = Some(Ephemeral {
                device: "wanted".into(),
            });
            saved.links.push(first.clone());
            first.id = "second-match".into();
            saved.links.push(first);
        }
        let (found, hit_cost) = measured(|| links.ephemeral_with("wanted"));
        assert_eq!(found.unwrap().id, "first-match");
        let (missing, miss_cost) = measured(|| links.ephemeral_with("missing"));
        assert!(missing.is_none());
        assert!(links.saved.try_lock().is_ok(), "lookup releases lock");
        eprintln!("lookup: {count} unrelated offers ({bytes} bytes each): hit={hit_cost:?}, miss={miss_cost:?}");
        (hit_cost, miss_cost)
    };
    let small = lookup(1, 16);
    let large = lookup(128, 16 * 1024);
    assert_eq!(small, large, "unrelated offer payloads must not be cloned");
    assert_eq!(large.1, (0, 0), "missing device allocates nothing");
}

#[test]
fn no_ephemeral_links_allocate_nothing_despite_permanent_offers() {
    let links = fixture(128, 16 * 1024);
    let (snapshot, cost) = measured(|| links.ephemeral());
    assert!(snapshot.is_empty());
    eprintln!("ephemeral: 128 permanent offers (16 KiB each): {cost:?} (allocations, bytes)");
    assert_eq!(cost, (0, 0), "excluded permanent offers must not be cloned");
    assert!(links.saved.try_lock().is_ok(), "snapshot releases lock");
}
