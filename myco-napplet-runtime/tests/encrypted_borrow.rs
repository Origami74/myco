//! Allocation regression for reveal's ignored event extensions.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use myco_napplet_runtime::nap::encrypted::reveal;
use myco_napplet_runtime::seams::{Envelope, Signer};
use myco_napplet_runtime::testing::TestSigner;
use nostr::{EventBuilder, Keys, Kind};
use serde_json::{json, Value};

struct CountingAllocator;
thread_local! {
    // None disables accounting, including fixture construction and assertions.
    static ALLOCATIONS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}
fn record(bytes: usize) {
    let _ = ALLOCATIONS.try_with(|counter| {
        if let Some((calls, total)) = counter.get() {
            counter.set(Some((calls + 1, total + bytes)));
        }
    });
}
// Forward every allocation unchanged to System. Count requested bytes, not live
// heap, and only on the current-thread Tokio test's thread.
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

async fn private_event(keys: &Keys) -> Value {
    let signer = TestSigner::with_keys(keys.clone());
    let ciphertext = signer
        .nip44_encrypt(&keys.public_key(), "private 🌱")
        .await
        .unwrap();
    let event = EventBuilder::new(Kind::Custom(30078), ciphertext)
        .sign_with_keys(keys)
        .unwrap();
    serde_json::to_value(event).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn reveal_does_not_copy_ignored_extension_payloads() {
    let keys = Keys::generate();
    let signer = TestSigner::with_keys(keys.clone());
    let event = private_event(&keys).await;
    let small = Envelope::new("relay.query.result").with_field("event", event.clone());
    let mut rich_event = event;
    rich_event["extension"] = json!({"nested": ["x".repeat(1024 * 1024)]});
    let rich = Envelope::new("relay.query.result").with_field("event", rich_event);
    // Warm crypto and runtime lazy state before either measured call.
    reveal(&signer, small.clone()).await;
    ALLOCATIONS.with(|counter| counter.set(Some((0, 0))));
    let small_result = reveal(&signer, small).await;
    let small_allocs = ALLOCATIONS.with(|counter| counter.replace(None).unwrap());
    ALLOCATIONS.with(|counter| counter.set(Some((0, 0))));
    let rich_result = reveal(&signer, rich).await;
    let rich_allocs = ALLOCATIONS.with(|counter| counter.replace(None).unwrap());
    assert_eq!(small_result.fields["event"]["content"], "private 🌱");
    assert_eq!(rich_result.fields["event"]["content"], "private 🌱");
    assert_eq!(
        rich_result.fields["event"]["extension"]["nested"][0]
            .as_str()
            .unwrap()
            .len(),
        1024 * 1024
    );
    eprintln!("reveal allocation calls/bytes: small={small_allocs:?}, rich={rich_allocs:?}");
    // Fixed slack tolerates small bookkeeping differences, but not a copy of
    // the ignored 1 MiB extension. Ciphertext and crypto work are identical.
    assert!(
        rich_allocs.1 <= small_allocs.1 + 4096,
        "ignored extension copied: small={small_allocs:?}, rich={rich_allocs:?}"
    );
}

struct ObservedSigner {
    inner: TestSigner,
    public_calls: std::sync::atomic::AtomicUsize,
    decrypt_calls: std::sync::atomic::AtomicUsize,
    absent: bool,
    refuse: bool,
}
impl ObservedSigner {
    fn new(keys: &Keys) -> Self {
        Self {
            inner: TestSigner::with_keys(keys.clone()),
            public_calls: std::sync::atomic::AtomicUsize::new(0),
            decrypt_calls: std::sync::atomic::AtomicUsize::new(0),
            absent: false,
            refuse: false,
        }
    }
    fn calls(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.public_calls.load(Relaxed),
            self.decrypt_calls.load(Relaxed),
        )
    }
}
#[async_trait::async_trait]
impl Signer for ObservedSigner {
    async fn public_key(&self) -> anyhow::Result<nostr::PublicKey> {
        self.public_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        anyhow::ensure!(!self.absent, "key unavailable");
        Ok(self.inner.public_key())
    }
    async fn sign(&self, unsigned: nostr::UnsignedEvent) -> anyhow::Result<nostr::Event> {
        self.inner.sign(unsigned).await
    }
    async fn nip44_decrypt(
        &self,
        peer: &nostr::PublicKey,
        ciphertext: &str,
    ) -> anyhow::Result<String> {
        self.decrypt_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        anyhow::ensure!(!self.refuse, "decrypt refused");
        self.inner.nip44_decrypt(peer, ciphertext).await
    }
}

#[tokio::test]
async fn reveal_changes_only_content_in_all_three_wire_locations() {
    let keys = Keys::generate();
    let signer = ObservedSigner::new(&keys);
    let mut event = private_event(&keys).await;
    event["extension"] = json!({"nested": [null, true, 42, "🌿"]});
    let frame = Envelope::new("relay.query.result")
        .with_id("request-1")
        .with_field("unrelated", json!({"event": event.clone()}))
        .with_field("event", event.clone())
        .with_field("result", json!({"event": event.clone(), "cursor": "next"}))
        .with_field(
            "events",
            json!([{"event": event.clone(), "relay": "local"}, {"other": true}, null]),
        );
    let mut expected = frame.clone();
    expected.fields["event"]["content"] = json!("private 🌱");
    expected.fields["result"]["event"]["content"] = json!("private 🌱");
    expected.fields["events"][0]["event"]["content"] = json!("private 🌱");
    assert_eq!(reveal(&signer, frame).await, expected);
    assert_eq!(signer.calls(), (1, 3));
}

#[tokio::test]
async fn invalid_events_stay_unchanged_without_decrypting() {
    let keys = Keys::generate();
    let signer = ObservedSigner::new(&keys);
    let event = private_event(&keys).await;
    let mut missing_id = event.clone();
    missing_id.as_object_mut().unwrap().remove("id");
    let mut invalid_type = event.clone();
    invalid_type["tags"] = json!(42);
    let mut invalid_signature = event.clone();
    invalid_signature["sig"] = json!("00".repeat(64));
    let mut forged_content = event.clone();
    forged_content["content"] = private_event(&Keys::generate()).await["content"].clone();
    let mut plaintext = event.clone();
    plaintext["content"] = json!("ordinary plaintext");
    let mut malformed_content = event.clone();
    malformed_content["content"] = json!(false);
    let other_author = private_event(&Keys::generate()).await;
    let events = vec![
        missing_id,
        invalid_type,
        invalid_signature,
        forged_content,
        plaintext,
        malformed_content,
        other_author,
        json!(null),
        json!({}),
    ];
    let frame = Envelope::new("relay.query.result").with_field(
        "events",
        Value::Array(
            events
                .into_iter()
                .map(|event| json!({"event": event, "extra": [1, 2]}))
                .collect(),
        ),
    );
    assert_eq!(reveal(&signer, frame.clone()).await, frame);
    assert_eq!(signer.calls(), (1, 0));
}

#[tokio::test]
async fn unavailable_or_refusing_signers_leave_original_json_unchanged() {
    let keys = Keys::generate();
    let mut event = private_event(&keys).await;
    event["extension"] = json!({"preserve": [1, false, null]});
    let frame = Envelope::new("relay.query.result").with_field(
        "events",
        json!([{"event": event.clone()}, {"event": event}]),
    );
    let mut absent = ObservedSigner::new(&keys);
    absent.absent = true;
    assert_eq!(reveal(&absent, frame.clone()).await, frame);
    assert_eq!(absent.calls(), (1, 0));
    let mut refusing = ObservedSigner::new(&keys);
    refusing.refuse = true;
    assert_eq!(reveal(&refusing, frame.clone()).await, frame);
    assert_eq!(refusing.calls(), (1, 2));
}
