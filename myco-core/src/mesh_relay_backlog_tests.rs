//! Allocation regression for the real handler, not a replacement serializer.
use super::*;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;

// Event/query clones allocate PAYLOAD bytes. An encoded JSON String grows past
// this threshold, so these counts isolate encoding from the retained Event vec.
const PAYLOAD: usize = 32 * 1024;
const ENCODED_ALLOCATION: usize = 48 * 1024;
thread_local! {
    static LARGE_ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}
pub(crate) struct EncodingAllocator;
pub(crate) static ALLOCATOR: EncodingAllocator = EncodingAllocator;
fn record(size: usize) {
    if size >= ENCODED_ALLOCATION {
        let _ = LARGE_ALLOCATIONS.try_with(|count| {
            if let Some(n) = count.get() {
                count.set(Some(n + 1));
            }
        });
    }
}
unsafe impl GlobalAlloc for EncodingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { crate::blossom_upload::allocation_tests::ALLOCATOR.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { crate::blossom_upload::allocation_tests::ALLOCATOR.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { crate::blossom_upload::allocation_tests::ALLOCATOR.realloc(ptr, layout, size) }
    }
}
struct EncodingMeasurement;
impl EncodingMeasurement {
    fn start() -> Self {
        LARGE_ALLOCATIONS.with(|n| assert!(n.replace(Some(0)).is_none()));
        Self
    }
    fn count(&self) -> usize {
        LARGE_ALLOCATIONS.with(|n| n.get().unwrap())
    }
}
impl Drop for EncodingMeasurement {
    fn drop(&mut self) {
        LARGE_ALLOCATIONS.with(|n| n.set(None));
    }
}

async fn backlog() -> Arc<RelayHub> {
    let store = Arc::new(RelayStore::in_memory());
    let keys = nostr::Keys::generate();
    for i in 0..32 {
        let event = nostr::EventBuilder::new(nostr::Kind::from(9), "x".repeat(PAYLOAD))
            .custom_created_at(nostr::Timestamp::from(1000 + i))
            .sign_with_keys(&keys)
            .unwrap();
        store.admit_event(event).await.unwrap();
    }
    RelayHub::new(store)
}

#[tokio::test]
async fn backlog_encodes_only_the_frame_being_consumed() {
    let hub = backlog().await;
    let mut subs = HashMap::new();
    let measurement = EncodingMeasurement::start();
    let replies = handle_client_frame(r#"["REQ","backlog",{"kinds":[9]}]"#, &hub, &mut subs).await;
    assert!(
        subs.contains_key("backlog"),
        "register before sending backlog"
    );
    assert_eq!(
        measurement.count(),
        0,
        "handler encoded backlog before demand"
    );
    let mut previous = u64::MAX;
    let mut frames = 0;
    let mut eose = false;
    for frame in replies {
        let encoded = measurement.count();
        let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(value[1], "backlog");
        if value[0] == "EVENT" {
            assert!(!eose, "EOSE must follow all backlog events");
            let created = value[2]["created_at"].as_u64().unwrap();
            assert!(created < previous, "backlog remains newest first");
            previous = created;
            frames += 1;
            assert_eq!(
                encoded, frames,
                "exactly one encoded buffer per consumed event"
            );
        } else {
            assert_eq!(value, serde_json::json!(["EOSE", "backlog"]));
            assert!(!eose);
            eose = true;
        }
    }
    assert_eq!(frames, 32);
    assert!(eose);
}

#[tokio::test]
async fn failed_send_drops_unencoded_backlog() {
    let hub = backlog().await;
    for fail_after in [0, 3] {
        let mut subs = HashMap::new();
        let measurement = EncodingMeasurement::start();
        // Deterministic send error: use the same send/await/break pattern as
        // handle_ws, without depending on OS TCP buffers or disconnect timing.
        let sink = futures_util::sink::unfold(0, move |sent, _frame: Message| async move {
            if sent == fail_after {
                Err(())
            } else {
                Ok(sent + 1)
            }
        });
        futures_util::pin_mut!(sink);
        let mut attempted = 0;
        for reply in
            handle_client_frame(r#"["REQ","backlog",{"kinds":[9]}]"#, &hub, &mut subs).await
        {
            attempted += 1;
            if sink.send(Message::text(reply)).await.is_err() {
                break;
            }
        }
        assert_eq!(attempted, fail_after + 1);
        assert_eq!(
            measurement.count(),
            attempted,
            "send failure must not encode any of the remaining events"
        );
    }
}

#[tokio::test]
async fn overlapping_filters_emit_matching_events_once_then_eose() {
    let hub = backlog().await;
    let other = nostr::EventBuilder::new(nostr::Kind::from(1), "not kind 9")
        .sign_with_keys(&nostr::Keys::generate())
        .unwrap();
    hub.accept_unforwarded(other).await.unwrap();
    let mut subs = HashMap::new();
    let replies = handle_client_frame(
        r#"["REQ","overlap",{"kinds":[9]},{"kinds":[9]}]"#,
        &hub,
        &mut subs,
    )
    .await;
    let frames: Vec<serde_json::Value> = replies
        .map(|frame| serde_json::from_str(&frame).unwrap())
        .collect();
    assert_eq!(frames.len(), 33);
    let mut ids = std::collections::HashSet::new();
    for frame in &frames[..32] {
        assert_eq!(frame[0], "EVENT");
        assert_eq!(frame[1], "overlap");
        assert_eq!(frame[2]["kind"], 9);
        assert!(ids.insert(frame[2]["id"].as_str().unwrap()));
    }
    assert_eq!(frames[32], serde_json::json!(["EOSE", "overlap"]));
    assert_eq!(subs["overlap"].len(), 2);
}

#[tokio::test]
async fn empty_backlog_and_ignored_frames_finish_without_extra_replies() {
    let hub = RelayHub::new(Arc::new(RelayStore::in_memory()));
    let mut subs = HashMap::new();
    let mut replies = handle_client_frame(r#"["REQ","empty",{}]"#, &hub, &mut subs).await;
    assert!(subs.contains_key("empty"));
    assert_eq!(replies.next(), Some(r#"["EOSE","empty"]"#.into()));
    assert_eq!(replies.next(), None);
    assert_eq!(replies.next(), None);
    for frame in [
        "invalid JSON",
        "{}",
        r#"["UNKNOWN"]"#,
        r#"["EVENT"]"#,
        r#"["EVENT",{}]"#,
        r#"["CLOSE","empty"]"#,
    ] {
        assert_eq!(
            handle_client_frame(frame, &hub, &mut subs).await.next(),
            None
        );
    }
    assert!(!subs.contains_key("empty"));
}
