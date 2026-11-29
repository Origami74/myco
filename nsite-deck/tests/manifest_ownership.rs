//! Regression coverage for retaining only one owned signed manifest during sync.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Mutex;

use async_trait::async_trait;
use nostr::{Event, EventBuilder, Filter, Keys, Kind, PublicKey, Tag};
use nsite_deck::testing::MemBlobs;
use nsite_deck::{
    import_site, sync_site, PeerSource, RelayBackend, SiteAddr, SyncOutcome, KIND_ROOT,
};

// An ignored signed tag makes a complete Event clone visible without depending
// on the allocation counts of the parser, signature verifier or async runtime.
const PAYLOAD_LEN: usize = 131_071;
thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static PAYLOAD_COPIES: Cell<usize> = const { Cell::new(0) };
}
struct CountingAllocator;

fn record(size: usize) {
    if size == PAYLOAD_LEN && TRACKING.try_with(Cell::get).unwrap_or(false) {
        let _ = PAYLOAD_COPIES.try_with(|count| count.set(count.get() + 1));
    }
}

// SAFETY: every allocation operation is forwarded unchanged to System. The
// thread-local counters neither allocate nor modify the returned allocation.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Default)]
struct RecordingRelay(Mutex<Vec<Event>>);
#[async_trait]
impl RelayBackend for RecordingRelay {
    async fn publish(&self, event: Event) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
    async fn query(&self, _: &[Filter]) -> anyhow::Result<Vec<Event>> {
        unreachable!("sync does not query its destination relay")
    }
}

fn manifest() -> Event {
    EventBuilder::new(Kind::from(KIND_ROOT), "")
        .tags([Tag::parse(["test-payload", &"x".repeat(PAYLOAD_LEN)]).unwrap()])
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

struct OneManifest(Mutex<Option<Event>>);

#[async_trait]
impl PeerSource for OneManifest {
    async fn fetch_manifest(
        &self,
        author: &PublicKey,
        d_tag: Option<&str>,
    ) -> anyhow::Result<Option<Event>> {
        let event = self.0.lock().unwrap().take().unwrap();
        assert_eq!(*author, event.pubkey);
        assert_eq!(d_tag, None);
        Ok(Some(event))
    }
    async fn fetch_blob(&self, _: &str, _: &[String]) -> anyhow::Result<Option<Vec<u8>>> {
        unreachable!("empty manifest has no blobs to fetch")
    }
}

#[tokio::test(flavor = "current_thread")]
async fn sync_does_not_duplicate_the_signed_manifest_payload() {
    let event = manifest();
    let expected = event.clone();
    let required_copies = verification_copies(&event);
    let addr = SiteAddr {
        author: event.pubkey,
        d_tag: None,
    };
    let source = OneManifest(Mutex::new(Some(event)));
    let relay = RecordingRelay::default();
    let blobs = MemBlobs::new();
    PAYLOAD_COPIES.with(|count| count.set(0));
    TRACKING.with(|tracking| tracking.set(true));
    let result = sync_site(&relay, &blobs, &source, &addr, &|_, _| {}).await;
    TRACKING.with(|tracking| tracking.set(false));
    let copies = PAYLOAD_COPIES.with(Cell::get);
    assert_eq!(result.unwrap(), SyncOutcome::Ready);
    assert_eq!(*relay.0.lock().unwrap(), vec![expected]);
    assert_eq!(
        copies, required_copies,
        "sync must move, not clone, signed event tags"
    );
}

fn verification_copies(event: &Event) -> usize {
    PAYLOAD_COPIES.with(|count| count.set(0));
    TRACKING.with(|tracking| tracking.set(true));
    let result = event.verify();
    TRACKING.with(|tracking| tracking.set(false));
    result.unwrap();
    PAYLOAD_COPIES.with(Cell::get)
}

#[tokio::test(flavor = "current_thread")]
async fn import_does_not_duplicate_the_signed_manifest_payload() {
    let event = manifest();
    let expected = event.clone();
    // Nostr's ID verification itself copies tag data. Measure that required
    // work separately, so this test only forbids the extra ownership clone.
    let required_copies = verification_copies(&event);
    let relay = RecordingRelay::default();
    let blobs = MemBlobs::new();
    PAYLOAD_COPIES.with(|count| count.set(0));
    TRACKING.with(|tracking| tracking.set(true));
    let result = import_site(&relay, &blobs, event, &[]).await;
    TRACKING.with(|tracking| tracking.set(false));
    let copies = PAYLOAD_COPIES.with(Cell::get);
    assert_eq!(result.unwrap(), SyncOutcome::Ready);
    assert_eq!(*relay.0.lock().unwrap(), vec![expected]);
    assert_eq!(
        copies, required_copies,
        "import must move, not clone, signed event tags"
    );
}
