use async_trait::async_trait;
use nostr::{Event, EventBuilder, Filter, Keys, Kind, Tag, Timestamp};
use nsite_deck::seams::{newest_in_slot, RelayBackend};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Mutex;

struct Allocator;
thread_local! {
    static MEASURE: Cell<bool> = const { Cell::new(false) };
    static BYTES: Cell<usize> = const { Cell::new(0) };
}
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        MEASURE.with(|active| {
            if active.get() {
                BYTES.with(|b| b.set(b.get() + layout.size()));
            }
        });
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, size: usize) -> *mut u8 {
        MEASURE.with(|active| {
            if active.get() {
                BYTES.with(|b| b.set(b.get() + size));
            }
        });
        System.realloc(ptr, old, size)
    }
}
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;
struct Answer(Mutex<Vec<Event>>);
#[async_trait]
impl RelayBackend for Answer {
    async fn publish(&self, _: Event) -> anyhow::Result<()> {
        unreachable!()
    }
    async fn query(&self, filters: &[Filter]) -> anyhow::Result<Vec<Event>> {
        assert!(filters.iter().all(|f| f.limit.is_none()));
        Ok(std::mem::take(&mut *self.0.lock().unwrap()))
    }
}
fn event(keys: &Keys, d: Option<&str>, at: u64) -> Event {
    EventBuilder::new(Kind::from(15128), "")
        .tags(d.map(|d| Tag::identifier(d.to_owned())))
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(keys)
        .unwrap()
}
#[tokio::test(flavor = "current_thread")]
async fn selecting_one_slot_does_not_allocate_a_sort_buffer() {
    let keys = Keys::generate();
    let template = event(&keys, None, 1);
    // A non-monotonic answer forces stable sort's scratch path. Signature
    // verification is the backend's responsibility, not this selector's.
    let mut events = Vec::new();
    for i in 0..2048 {
        let mut e = template.clone();
        e.created_at = Timestamp::from((i * 997 % 2048) as u64);
        events.push(e);
    }
    let relay = Answer(Mutex::new(events));
    BYTES.with(|b| b.set(0));
    MEASURE.with(|a| a.set(true));
    let got = newest_in_slot(&relay, 15128, &keys.public_key(), None)
        .await
        .unwrap()
        .unwrap();
    MEASURE.with(|a| a.set(false));
    let bytes = BYTES.with(Cell::get);
    assert_eq!(got.created_at.as_secs(), 2047);
    eprintln!("slot selection requested allocation bytes: {bytes}");
    assert!(
        bytes < 16_384,
        "selection allocated {bytes} bytes for a pre-owned answer"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn named_slot_selection_borrows_identifiers_from_the_answer() {
    let keys = Keys::generate();
    let d = "d".repeat(1024);
    let template = event(&keys, Some(&d), 1);
    let relay = Answer(Mutex::new(vec![template; 1024]));
    BYTES.with(|b| b.set(0));
    MEASURE.with(|a| a.set(true));
    let got = newest_in_slot(&relay, 35128, &keys.public_key(), Some(&d))
        .await
        .unwrap()
        .unwrap();
    MEASURE.with(|a| a.set(false));
    let bytes = BYTES.with(Cell::get);
    assert_eq!(got.created_at.as_secs(), 1);
    eprintln!("named slot requested allocation bytes: {bytes}");
    assert!(
        bytes < 16_384,
        "identifier selection allocated {bytes} bytes"
    );
}

#[tokio::test]
async fn selection_filters_before_choosing_and_preserves_first_timestamp_tie() {
    let keys = Keys::generate();
    let wrong = event(&keys, Some("wrong"), 100);
    let first = event(&keys, None, 20);
    let mut tied = first.clone();
    tied.content = "distinguish tie".into();
    let relay = Answer(Mutex::new(vec![
        event(&keys, None, 5),
        wrong,
        first.clone(),
        tied,
    ]));
    let got = newest_in_slot(&relay, 15128, &keys.public_key(), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.content, first.content);
    assert_eq!(got.created_at.as_secs(), 20);
    let relay = Answer(Mutex::new(vec![event(&keys, Some("wrong"), 100)]));
    assert!(newest_in_slot(&relay, 15128, &keys.public_key(), None)
        .await
        .unwrap()
        .is_none());
    let relay = Answer(Mutex::new(vec![
        event(&keys, Some("wanted"), 7),
        event(&keys, Some("wrong"), 100),
    ]));
    assert_eq!(
        newest_in_slot(&relay, 35128, &keys.public_key(), Some("wanted"))
            .await
            .unwrap()
            .unwrap()
            .created_at
            .as_secs(),
        7
    );
}
