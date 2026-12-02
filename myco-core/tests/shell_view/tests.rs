use super::*;
use nostr::Keys;
use serde_json::json;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

struct Counting;
thread_local! {
    static COUNT: Cell<Option<usize>> = const { Cell::new(None) };
}
fn requested(size: usize) {
    COUNT.with(|n| {
        if let Some(bytes) = n.get() {
            n.set(Some(bytes + size));
        }
    });
}
// Test-only allocator: delegates all actual allocation/deallocation to System.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        requested(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        requested(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        requested(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct Fixture {
    links: link::Links,
    dir: std::path::PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).unwrap();
    }
}
fn fixture(payload: usize) -> Fixture {
    let dir = std::env::temp_dir().join(format!("myco-shell-view-{}", id::token()));
    std::fs::create_dir_all(&dir).unwrap();
    let peer = Keys::parse(&"02".repeat(32)).unwrap();
    let content = link::OfferContent {
        services: (0..24)
            .map(|_| link::Service {
                kind: "relay".into(),
                url: format!("http://peer.fips/{}", "x".repeat(payload)),
                read: true,
                write: true,
                own: false,
            })
            .collect(),
    };
    let offer = link::sign_offer(&peer, &content, Some("Signed name"));
    offer.verify().unwrap();
    let n = id::NeighborhoodId::from_name("club");
    let entries: Vec<_> = ["z-first", "a-second"]
        .iter()
        .map(|handle| {
            json!({
                "id": handle, "secret": "01".repeat(32), "peer": peer.public_key().to_hex(),
                "neighborhoods": [n], "peerOffer": offer, "name": null, "created": 1,
                "pending": [{"id": n, "name": "Waiting"}]
            })
        })
        .collect();
    std::fs::write(
        dir.join(link::FILE),
        serde_json::to_vec(&json!({"links":entries})).unwrap(),
    )
    .unwrap();
    Fixture {
        links: link::Links::open(&dir),
        dir,
    }
}
fn measured_builds(links: &link::Links) -> usize {
    COUNT.with(|n| n.set(Some(0)));
    for _ in 0..16 {
        black_box(view::build(black_box(&[]), black_box(links), false));
    }
    COUNT.with(|n| n.replace(None).unwrap())
}
#[test]
fn serialized_view_matches_prechange_source_before_and_after_contact() {
    let f = fixture(2048);
    let mut club = store::Record::new(id::NeighborhoodId::from_name("club"), "Club", false);
    club.policy
        .share_off
        .insert(extensions::MYCO_RELEASE.into());
    let records = [store::Record::new(nearby::id(), "Nearby", true), club];
    for seen in [false, true] {
        if seen {
            f.links.mark_seen("z-first");
        }
        for on in [false, true] {
            assert_eq!(
                serde_json::to_value(view::build(&records, &f.links, on)).unwrap(),
                serde_json::to_value(baseline_view::build(&records, &f.links, on)).unwrap()
            );
        }
    }
    assert_eq!(
        serde_json::to_value(view::build(&[], &f.links, false)).unwrap(),
        serde_json::to_value(baseline_view::build(&[], &f.links, false)).unwrap()
    );
}

#[test]
fn real_view_build_allocation_is_independent_of_signed_offer_payload() {
    let lean = fixture(0);
    let rich = fixture(2048);
    let a = measured_builds(&lean.links);
    let b = measured_builds(&rich.links);
    println!("16 real view::build calls: lean={a} rich={b} requested bytes");
    assert_eq!(
        a, b,
        "shell projection must not allocate discarded signed offers"
    );
    assert_eq!(
        serde_json::to_value(view::build(&[], &lean.links, false)).unwrap(),
        serde_json::to_value(view::build(&[], &rich.links, false)).unwrap()
    );
}
