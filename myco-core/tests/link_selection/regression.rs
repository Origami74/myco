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
// Test-only allocator; all operations delegate unchanged to System. Thread-local
// measurement excludes setup, assertions and other test-runner threads.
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

pub(crate) fn measured<T>(f: impl FnOnce() -> T) -> (T, (usize, usize)) {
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

pub(crate) fn fixture(count: usize, payload_bytes: usize) -> Links {
    let links = Links::open(Path::new("/nonexistent-link-selection-regression"));
    let keys = Keys::generate();
    let event = EventBuilder::new(Kind::from(K_OFFER), "x".repeat(payload_bytes))
        .sign_with_keys(&keys)
        .unwrap();
    links.saved.lock().unwrap().links = (0..count)
        .map(|i| Link {
            id: format!("link-{i}"),
            secret: keys.secret_key().to_secret_hex(),
            peer: keys.public_key().to_hex(),
            neighborhoods: [NeighborhoodId::from_name("unrelated")].into(),
            peer_offer: Some(event.clone()),
            name: Some("peer".into()),
            created: 1,
            pending: vec![Shared {
                id: NeighborhoodId::from_name("pending"),
                name: "pending".into(),
            }],
            ephemeral: None,
        })
        .collect();
    links
}

pub(crate) fn carrying_fixture(count: usize, payload_bytes: usize, n: NeighborhoodId) -> Links {
    let links = fixture(count, payload_bytes);
    for link in &mut links.saved.lock().unwrap().links {
        link.neighborhoods.insert(n);
    }
    links
}

#[test]
fn carrying_allocates_only_for_selected_owned_snapshots() {
    let wanted = NeighborhoodId::from_name("wanted");
    let links = fixture(128, 16 * 1024);
    let (missing, miss_cost) = measured(|| links.carrying(wanted));
    assert!(missing.is_empty());
    eprintln!("carrying miss: 128 unrelated 16 KiB offers: {miss_cost:?}");

    let mut target = fixture(1, 32).saved.lock().unwrap().links[0].clone();
    target.neighborhoods.insert(wanted);
    target.id = "z-first".into();
    let lookup = |count, bytes| {
        let links = fixture(count, bytes);
        {
            let mut saved = links.saved.lock().unwrap();
            saved.links.insert(0, target.clone());
            let mut second = target.clone();
            second.id = "a-second".into();
            second.ephemeral = Some(Ephemeral {
                device: "device".into(),
            });
            saved.links.push(second);
        }
        let (mut snapshot, cost) = measured(|| links.carrying(wanted));
        let mut saved = links.saved.try_lock().expect("snapshot releases lock");
        let expected: Vec<_> = saved
            .links
            .iter()
            .filter(|l| l.neighborhoods.contains(&wanted))
            .cloned()
            .collect();
        assert_eq!(
            snapshot, expected,
            "complete Link snapshots, in saved order"
        );
        assert_eq!(
            snapshot.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
            ["z-first", "a-second"]
        );
        snapshot[0].peer_offer.as_mut().unwrap().content.clear();
        snapshot[0].pending[0].name.clear();
        assert_eq!(saved.links[0], target, "snapshots do not alias saved data");
        saved.links.clear();
        drop(saved);
        assert_eq!(snapshot[1].peer_offer.as_ref().unwrap().content.len(), 32);
        assert!(links.carrying(wanted).is_empty());
        eprintln!("carrying hit: {count} unrelated offers ({bytes} bytes each): {cost:?}");
        cost
    };
    let small = lookup(1, 16);
    let large = lookup(128, 16 * 1024);
    assert_eq!(
        miss_cost,
        (0, 0),
        "empty match must not clone unrelated offers"
    );
    assert_eq!(
        small, large,
        "unrelated offer size/count must not affect allocation"
    );
    assert!(small.0 > 0, "selected links remain owned snapshots");
}
