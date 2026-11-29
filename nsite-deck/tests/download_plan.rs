use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use async_trait::async_trait;
use nostr::{Event, EventBuilder, Keys, Kind, PublicKey, Tag};
use nsite_deck::model::Manifest;
use nsite_deck::seams::PeerSource;
use nsite_deck::sync::{stage_blobs, SyncOutcome};
use nsite_deck::testing::MemBlobs;

// Thread-local accounting isolates concurrent tests. Only the real stage_blobs
// call up to its first progress callback is measured (the download plan), not
// fixture construction, executor setup, transport, or blob storage.
struct CountingAllocator;
thread_local! {
    static TRACK: Cell<bool> = const { Cell::new(false) };
    static BYTES: Cell<usize> = const { Cell::new(0) };
}
fn account(bytes: usize) {
    let _ = TRACK.try_with(|track| {
        if track.get() {
            let _ = BYTES.try_with(|count| count.set(count.get() + bytes));
        }
    });
}
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        account(layout.size());
        // SAFETY: forward the unchanged layout to the system allocator.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr and layout came from this allocator's System allocation.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        account(size);
        // SAFETY: forward the allocation and requested size unchanged.
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

struct MissingSource;
#[async_trait]
impl PeerSource for MissingSource {
    async fn fetch_manifest(
        &self,
        _: &PublicKey,
        _: Option<&str>,
    ) -> anyhow::Result<Option<Event>> {
        panic!("staging must not fetch a manifest")
    }
    async fn fetch_blob(&self, _: &str, _: &[String]) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

fn alias_manifest(aliases: usize, hash_len: usize) -> Manifest {
    // Parsing currently accepts arbitrary nonempty hash lengths. Exercise both
    // ordinary SHA256 names and long untrusted names without changing that policy.
    let hash = "a".repeat(hash_len);
    let mut tags = vec![Tag::parse(["path", "/favicon.ico", &hash]).unwrap()];
    for i in 0..aliases {
        tags.push(Tag::parse(["path", &format!("/alias/{i:05}"), &hash]).unwrap());
    }
    let event = EventBuilder::new(Kind::from(15128), "")
        .tags(tags)
        .sign_with_keys(&Keys::generate())
        .unwrap();
    event.verify().unwrap();
    Manifest::from_event(event).unwrap()
}

#[test]
fn stage_plan_allocation_does_not_scale_with_aliases_or_hash_length() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut measurements = Vec::new();
    for hash_len in [64, 4096] {
        for aliases in [8, 2048] {
            let manifest = alias_manifest(aliases, hash_len);
            let blobs = MemBlobs::new();
            let initial = Cell::new(None);
            // Mutex makes the callback Sync, as required by the public API.
            let initial = std::sync::Mutex::new(initial);
            let progress = |present, total| {
                TRACK.with(|track| track.set(false));
                let slot = initial.lock().unwrap();
                if slot.get().is_none() {
                    slot.set(Some((present, total)));
                }
            };
            BYTES.with(|count| count.set(0));
            let outcome = runtime
                .block_on(async {
                    TRACK.with(|track| track.set(true));
                    stage_blobs(&blobs, &MissingSource, &manifest, &progress).await
                })
                .unwrap();
            TRACK.with(|track| track.set(false));
            let allocated = BYTES.with(Cell::get);
            assert_eq!(
                outcome,
                SyncOutcome::Incomplete {
                    present: 0,
                    total: 1
                }
            );
            assert_eq!(initial.lock().unwrap().get(), Some((0, 1)));
            eprintln!("hash_len={hash_len} aliases={aliases} plan_allocated_bytes={allocated}");
            // Ample room for Vec/HashSet metadata for one unique borrowed hash;
            // no room for cloning even one long name or every rejected alias.
            measurements.push((hash_len, aliases, allocated));
        }
    }
    for (hash_len, aliases, allocated) in measurements {
        assert!(allocated <= 1024, "download plan allocated {allocated} bytes for {aliases} aliases of a {hash_len}-byte hash; borrow manifest hashes");
    }
}
