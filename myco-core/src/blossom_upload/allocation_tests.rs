//! Count payload-sized client allocations, not the loopback servers' buffers.
use super::*;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;

pub(crate) struct CountingAllocator;
thread_local! {
    static PAYLOAD_SIZE: Cell<usize> = const { Cell::new(0) };
    static COPIES: Cell<usize> = const { Cell::new(0) };
}

fn record(size: usize) {
    PAYLOAD_SIZE.with(|threshold| {
        if threshold.get() != 0 && size >= threshold.get() {
            COPIES.with(|copies| copies.set(copies.get() + 1));
        }
    });
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { crate::neighbor::frames::tests::ALLOCATOR.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { crate::neighbor::frames::tests::ALLOCATOR.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { crate::neighbor::frames::tests::ALLOCATOR.realloc(ptr, layout, size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { crate::neighbor::frames::tests::ALLOCATOR.dealloc(ptr, layout) }
    }
}

pub(crate) static ALLOCATOR: CountingAllocator = CountingAllocator;

#[tokio::test(flavor = "current_thread")]
async fn retries_and_mirror_share_one_payload_allocation() {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let servers = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let (refusing, refused) = tests::fake_blossom(None, true).await;
                let (primary, accepted) = tests::fake_blossom(None, false).await;
                let (mirror, mirrored) = tests::fake_blossom(None, false).await;
                ready_tx
                    .send((
                        vec![refusing, primary, mirror],
                        [refused, accepted, mirrored],
                    ))
                    .unwrap();
                let _ = stop_rx.await;
            });
    });
    let (urls, seen) = ready_rx.recv().unwrap();
    let bytes: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
    let blob = tests::blob(&bytes);
    let (up, _) = tests::uploader(
        tests::mem_relay(),
        Arc::new(myco_napplet_runtime::testing::TestSigner::new()),
        urls.clone(),
    );

    COPIES.with(|copies| copies.set(0));
    PAYLOAD_SIZE.with(|size| size.set(bytes.len()));
    let result = up.upload(&blob).await;
    PAYLOAD_SIZE.with(|size| size.set(0));
    let copies = COPIES.with(Cell::get);

    let _ = stop_tx.send(());
    servers.join().unwrap();
    let done = result.unwrap();
    assert_eq!(done.url, format!("{}/{}.png", urls[1], blob.sha256));
    assert_eq!(
        done.fallback_urls,
        [format!("{}/{}.png", urls[2], blob.sha256)]
    );
    for server in seen {
        let received = server.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].1, bytes);
    }
    assert_eq!(
        copies, 1,
        "retries and mirroring must not copy the payload again"
    );
}
