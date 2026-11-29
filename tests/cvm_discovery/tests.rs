use nostr::{EventBuilder, Keys, Kind, Tag};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;
thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}
fn record(bytes: usize) {
    if ENABLED.try_with(Cell::get).unwrap_or(false) {
        COUNTS.with(|counts| {
            let (calls, total) = counts.get();
            counts.set((calls + 1, total + bytes));
        });
    }
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        System.realloc(ptr, layout, size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn event(keys: &Keys, kind: u16, at: u64, content: &str, tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .custom_created_at(Timestamp::from(at))
        .tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap()))
        .sign_with_keys(keys)
        .unwrap()
}
fn measured(events: Vec<Event>) -> (Vec<Found>, (usize, usize)) {
    COUNTS.with(|c| c.set((0, 0)));
    ENABLED.with(|c| c.set(true));
    let result = servers_of(&ANNOUNCEMENT_KINDS, events);
    ENABLED.with(|c| c.set(false));
    (result, COUNTS.with(Cell::get))
}

fn keys() -> Keys {
    Keys::parse("0000000000000000000000000000000000000000000000000000000000000001").unwrap()
}

#[test]
fn capability_content_is_ignored_including_malformed_json() {
    for (kind, capability) in [
        (11317, "tools"),
        (11318, "resources"),
        (11319, "resources"),
        (11320, "prompts"),
    ] {
        for content in ["{}", "not json", "{\"serverInfo\":{\"name\":\"ignored\"},\"instructions\":\"ignored\",\"capabilities\":{\"ignored\":{}}}"] {
            let found = servers_of(&ANNOUNCEMENT_KINDS, vec![event(&keys(), kind, 10, content, &[])]);
            assert_eq!(found[0].capabilities, [capability]);
            assert_eq!(found[0].name, None);
            assert_eq!(found[0].description, None);
            assert_eq!(found[0].encryption, None);
        }
    }
}

#[test]
fn newest_replaces_older_but_equal_timestamp_keeps_first() {
    let k = keys();
    for times in [[10, 20, 15], [20, 10, 20]] {
        let events = times
            .iter()
            .enumerate()
            .map(|(i, at)| {
                event(
                    &k,
                    KIND_SERVER,
                    *at,
                    "{}",
                    &[&["name", &format!("event-{i}")]],
                )
            })
            .collect();
        let found = servers_of(&ANNOUNCEMENT_KINDS, events);
        assert_eq!(found[0].newest, Timestamp::from(20));
        assert_eq!(
            found[0].name.as_deref(),
            Some(if times[0] == 20 { "event-0" } else { "event-1" })
        );
    }
}

#[test]
fn server_json_tags_encryption_and_search_are_preserved() {
    let k = keys();
    let content = r#"{"serverInfo":{"name":"JSON name"},"instructions":"JSON instructions","capabilities":{"tools":{},"resources":{}}}"#;
    let fallback = servers_of(
        &ANNOUNCEMENT_KINDS,
        vec![event(&k, KIND_SERVER, 12, content, &[])],
    );
    assert_eq!(fallback[0].name.as_deref(), Some("JSON name"));
    assert_eq!(
        fallback[0].description.as_deref(),
        Some("JSON instructions")
    );
    assert_eq!(fallback[0].encryption, Some((Timestamp::from(12), false)));
    assert!(fallback[0].matches("json"));
    assert_eq!(fallback[0].relay_list_at, None);
    assert!(fallback[0].relays.is_empty());
    assert_eq!(fallback[0].capabilities, ["resources", "tools"]);
    let tagged = servers_of(
        &ANNOUNCEMENT_KINDS,
        vec![event(
            &k,
            KIND_SERVER,
            13,
            content,
            &[
                &["name", "Tag name"],
                &["about", "Tag about"],
                &["support_encryption"],
            ],
        )],
    );
    assert_eq!(tagged[0].name.as_deref(), Some("Tag name"));
    assert_eq!(tagged[0].description.as_deref(), Some("Tag about"));
    assert_eq!(tagged[0].encryption, Some((Timestamp::from(13), true)));
    let malformed = servers_of(
        &ANNOUNCEMENT_KINDS,
        vec![event(
            &k,
            KIND_SERVER,
            14,
            "{broken",
            &[&["name", "Still tagged"]],
        )],
    );
    assert_eq!(malformed[0].name.as_deref(), Some("Still tagged"));
    assert!(malformed[0].capabilities.is_empty());
}

#[test]
fn prices_come_from_selected_events_tags_not_content() {
    let k = keys();
    for (price, expected) in [
        ("100", true),
        ("0-100", true),
        ("0", false),
        ("nonsense", false),
    ] {
        let found = servers_of(
            &ANNOUNCEMENT_KINDS,
            vec![event(
                &k,
                11317,
                20,
                r#"{"price":999}"#,
                &[&["cap", "tool:x", price, "sats"]],
            )],
        );
        assert_eq!(found[0].priced, expected);
        assert_eq!(
            found[0].to_json().get("paymentRequired"),
            if expected {
                Some(&Value::Bool(true))
            } else {
                None
            }
        );
    }
    let found = servers_of(
        &ANNOUNCEMENT_KINDS,
        vec![
            event(&k, 11317, 10, "{}", &[&["cap", "tool:x", "100"]]),
            event(&k, 11317, 20, "{}", &[]),
        ],
    );
    assert!(!found[0].priced);
}

#[test]
fn requested_kinds_dedup_and_server_sort_are_preserved() {
    let a = keys();
    let b =
        Keys::parse("0000000000000000000000000000000000000000000000000000000000000002").unwrap();
    let events = vec![
        event(&a, 11317, 10, "{}", &[]),
        event(&a, 11318, 30, "{}", &[]),
        event(&a, 11319, 30, "{}", &[]),
        event(&b, 11317, 40, "{}", &[]),
        event(&b, KIND_SERVER, 99, "{}", &[]),
    ];
    let found = servers_of(&[11317, 11318, 11319], events);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].pubkey, b.public_key());
    assert_eq!(found[0].newest, Timestamp::from(40));
    assert_eq!(
        found[1]
            .capabilities
            .iter()
            .filter(|c| *c == "resources")
            .count(),
        1
    );
    let tied = servers_of(
        &[11317],
        vec![
            event(&a, 11317, 40, "{}", &[]),
            event(&b, 11317, 40, "{}", &[]),
        ],
    );
    assert!(tied[0].pubkey < tied[1].pubkey);
    assert!(servers_of(&[], vec![event(&a, 11317, 10, "{}", &[])]).is_empty());
}

#[test]
fn unused_capability_payloads_do_not_scale_discovery_allocations() {
    let keys =
        Keys::parse("0000000000000000000000000000000000000000000000000000000000000001").unwrap();
    // Rich valid JSON catches both cloning owned Event content and parsing ignored JSON.
    // Distinct keys/strings force real serde_json object/string allocations.
    let rich = json!({"items": (0..512).map(|n| json!({"name": format!("tool-{n}"), "schema": "x".repeat(128)})).collect::<Vec<_>>()}).to_string();
    let kinds = [11317, 11318, 11319, 11320];
    let small = kinds
        .iter()
        .map(|k| event(&keys, *k, 10, "{}", &[]))
        .collect();
    let large = kinds
        .iter()
        .map(|k| event(&keys, *k, 10, &rich, &[]))
        .collect();
    let (mut small_result, small_alloc) = measured(small);
    let (mut large_result, large_alloc) = measured(large);
    // Capability order follows randomized HashMap traversal, not a wire guarantee.
    small_result[0].capabilities.sort();
    large_result[0].capabilities.sort();
    println!(
        "payload_bytes={} small_calls={} small_bytes={} rich_calls={} rich_bytes={}",
        rich.len(),
        small_alloc.0,
        small_alloc.1,
        large_alloc.0,
        large_alloc.1
    );
    assert_eq!(small_result[0].to_json(), large_result[0].to_json());
    assert_eq!(
        large_alloc, small_alloc,
        "ignored payload size must not change discovery allocation calls or bytes"
    );
}
