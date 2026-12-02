//! Outbound neighborhood relay frames, serialized without an owned JSON tree.

use nostr::Event;
use serde::Serialize;

pub(super) fn publish(event: &Event) -> String {
    serde_json::to_string(&("EVENT", event)).expect("relay publish serializes")
}

pub(super) fn delivery(sub: &impl Serialize, event: &Event) -> String {
    serde_json::to_string(&("EVENT", sub, event)).expect("relay delivery serializes")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use nostr::{Event, EventBuilder, Keys, Kind, Tag};
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    // Count requested allocation/reallocation bytes only on the measuring test's
    // thread; event construction, decoding and parallel tests are outside it.
    pub(crate) struct Counting;
    thread_local! {
        static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
    }
    fn record(bytes: usize) {
        let _ = BYTES.try_with(|n| {
            if let Some(total) = n.get() {
                n.set(Some(total + bytes));
            }
        });
    }
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            System.alloc(layout)
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            System.dealloc(ptr, layout);
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            record(size);
            System.realloc(ptr, layout, size)
        }
    }
    pub(crate) static ALLOCATOR: Counting = Counting;

    fn allocated(f: impl FnOnce() -> String) -> (String, usize) {
        BYTES.with(|n| n.set(Some(0)));
        let output = f();
        let bytes = BYTES.with(|n| n.replace(None).unwrap());
        (output, bytes)
    }

    fn rich_event() -> Event {
        let tags = (0..64)
            .map(|i| Tag::parse(["x", &format!("{i}: café 雪 \"quoted\" \\ slash\n\t")]).unwrap());
        EventBuilder::new(Kind::TextNote, "雪 café \"hello\" \\ \n\t".repeat(256))
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    #[test]
    fn staged_delivery_precedes_eose_and_keeps_control_shapes() {
        let event = rich_event();
        let sub = serde_json::json!("sub 雪 \" \\ \n\t");
        let mut replies: Vec<String> = [&event, &event]
            .into_iter()
            .map(|e| delivery(&sub, e))
            .collect();
        replies.push(serde_json::json!(["EOSE", sub]).to_string());
        replies.push(
            serde_json::json!([
                "OK",
                event.id.to_hex(),
                false,
                "restricted: no relay writes here"
            ])
            .to_string(),
        );
        replies.push(
            serde_json::json!(["CLOSED", sub, "restricted: no relay reads here"]).to_string(),
        );
        let decoded: Vec<serde_json::Value> = replies
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(
            decoded,
            vec![
                serde_json::json!(["EVENT", sub, event]),
                serde_json::json!(["EVENT", sub, event]),
                serde_json::json!(["EOSE", sub]),
                serde_json::json!([
                    "OK",
                    event.id.to_hex(),
                    false,
                    "restricted: no relay writes here"
                ]),
                serde_json::json!(["CLOSED", sub, "restricted: no relay reads here"]),
            ]
        );
    }

    #[test]
    fn delivery_preserves_subscription_values_and_signed_events() {
        let event = rich_event();
        for sub in [
            serde_json::json!("sub 雪 \" \\ \n\t"),
            serde_json::Value::Null,
            serde_json::json!([1, {"odd": "subscription"}]),
        ] {
            let frame = delivery(&sub, &event);
            let (command, decoded_sub, decoded): (String, serde_json::Value, Event) =
                serde_json::from_str(&frame).unwrap();
            assert_eq!(command, "EVENT");
            assert_eq!(decoded_sub, sub);
            assert_eq!(decoded, event);
            decoded.verify().unwrap();
        }
        let sub = "live 雪 \" \\ \n\t".to_string();
        assert_eq!(
            delivery(&sub, &event),
            delivery(&serde_json::json!(sub), &event)
        );
    }

    #[test]
    fn publish_allocates_less_than_json_tree() {
        let event = rich_event();
        let (legacy, legacy_bytes) = allocated(|| serde_json::json!(["EVENT", event]).to_string());
        let (direct, direct_bytes) = allocated(|| publish(&event));
        eprintln!("publish: direct={direct_bytes} legacy={legacy_bytes} allocated bytes");
        let (command, decoded): (String, Event) = serde_json::from_str(&direct).unwrap();
        assert_eq!(command, "EVENT");
        assert_eq!(decoded, event);
        decoded.verify().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&direct).unwrap(),
            serde_json::from_str::<serde_json::Value>(&legacy).unwrap()
        );
        assert!(
            direct_bytes < legacy_bytes,
            "publish must avoid the owned JSON tree: direct={direct_bytes}, legacy={legacy_bytes}"
        );
    }

    #[test]
    fn delivery_allocates_less_than_json_tree() {
        let event = rich_event();
        let sub = serde_json::json!("sub 雪 \" \\ \n\t");
        let (legacy, legacy_bytes) =
            allocated(|| serde_json::json!(["EVENT", sub, event]).to_string());
        let (direct, direct_bytes) = allocated(|| delivery(&sub, &event));
        eprintln!("delivery: direct={direct_bytes} legacy={legacy_bytes} allocated bytes");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&direct).unwrap(),
            serde_json::from_str::<serde_json::Value>(&legacy).unwrap()
        );
        assert!(
            direct_bytes < legacy_bytes,
            "delivery must avoid the owned JSON tree: direct={direct_bytes}, legacy={legacy_bytes}"
        );
    }
}
