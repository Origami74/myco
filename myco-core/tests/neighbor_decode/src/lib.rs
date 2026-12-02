#![cfg(test)]

mod actual {
    include!(concat!(env!("OUT_DIR"), "/receive.rs"));
}

use nostr::{Event, EventBuilder, Filter, Keys, Kind};
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;
thread_local! {
    static BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}
fn count(bytes: usize) {
    BYTES.with(|counter| {
        if let Some(total) = counter.get() {
            counter.set(Some(total + bytes));
        }
    });
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        System.alloc_zeroed(layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        System.realloc(ptr, layout, size)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn measured<T>(f: impl FnOnce() -> T) -> (T, usize) {
    BYTES.with(|counter| counter.set(Some(0)));
    let result = f();
    let bytes = BYTES.with(|counter| counter.replace(None).unwrap());
    (result, bytes)
}
fn signed() -> Value {
    let keys =
        Keys::parse("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef").unwrap();
    serde_json::to_value(
        EventBuilder::new(Kind::TextNote, "hello 🦀\nreceive")
            .sign_with_keys(&keys)
            .unwrap(),
    )
    .unwrap()
}

type EventDecoder = fn(&Value) -> Result<Event, serde_json::Error>;
fn event_decoders() -> [(&'static str, EventDecoder, bool); 3] {
    [
        ("service", actual::service_event, false),
        ("pull", actual::pull_event, true),
        ("follow", actual::follow_event, true),
    ]
}
fn input(event: &Value, envelope: bool) -> Value {
    if envelope {
        json!(["EVENT", "sub", event])
    } else {
        event.clone()
    }
}

#[test]
fn ignored_extensions_do_not_allocate_a_second_json_tree() {
    let small = signed();
    let mut large = small.clone();
    large["extension"] = json!({"nested": ["x".repeat(48 * 1024)]});
    let mut regressions = Vec::new();
    for (name, decode, envelope) in event_decoders() {
        let small = input(&small, envelope);
        let large = input(&large, envelope);
        let (a, small_bytes) = measured(|| decode(&small).unwrap());
        let (b, large_bytes) = measured(|| decode(&large).unwrap());
        assert_eq!(a, b);
        assert!(b.verify().is_ok());
        println!("{name}: small={small_bytes}, ignored_48KiB={large_bytes}");
        if large_bytes > small_bytes + 4096 {
            regressions.push(name);
        }
    }
    let small = json!({"kinds": [1], "limit": 10});
    let mut large = small.clone();
    large["extension"] = json!({"nested": ["x".repeat(48 * 1024)]});
    let (a, small_bytes) = measured(|| actual::service_filter(&small).unwrap());
    let (b, large_bytes) = measured(|| actual::service_filter(&large).unwrap());
    assert_eq!(a, b);
    println!("filter: small={small_bytes}, ignored_48KiB={large_bytes}");
    if large_bytes > small_bytes + 4096 {
        regressions.push("filter");
    }
    assert!(
        regressions.is_empty(),
        "receive subtree clones: {regressions:?}"
    );
}

#[test]
fn signed_event_and_malformed_fields_match_owned_decoder() {
    let valid = signed();
    let mut cases = vec![
        valid.clone(),
        Value::Null,
        json!([]),
        json!(17),
        json!("bad"),
        json!({}),
    ];
    for field in [
        "id",
        "pubkey",
        "created_at",
        "kind",
        "tags",
        "content",
        "sig",
    ] {
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove(field);
        cases.push(missing);
        for bad in [
            Value::Null,
            json!(false),
            json!({"x": 1}),
            json!([]),
            json!(-1),
            json!("invalid"),
        ] {
            let mut malformed = valid.clone();
            malformed[field] = bad;
            cases.push(malformed);
        }
    }
    // Decode success is distinct from cryptographic validity; callers still verify.
    let mut tampered = valid.clone();
    tampered["content"] = json!("tampered");
    cases.push(tampered);
    let mut diagnostic_differences = 0;
    for (i, value) in cases.iter().enumerate() {
        let old = serde_json::from_value::<Event>(value.clone());
        for (name, decode, envelope) in event_decoders() {
            let new = decode(&input(value, envelope));
            assert_eq!(new.is_ok(), old.is_ok(), "{name} case {i}: {value}");
            if let (Err(new), Err(old)) = (&new, &old) {
                if new.to_string() != old.to_string() {
                    diagnostic_differences += 1;
                    println!("{name} case {i} diagnostic: owned={old}; borrowed={new}");
                }
            }
            if let (Ok(new), Ok(old)) = (new, &old) {
                assert_eq!(&new, old);
                assert_eq!(new.verify().is_ok(), old.verify().is_ok());
            }
        }
    }
    for (name, decode, envelope) in event_decoders() {
        if envelope {
            for frame in [
                json!(["EVENT"]),
                json!(["EVENT", "sub"]),
                json!({}),
                Value::Null,
            ] {
                assert!(decode(&frame).is_err(), "{name}: {frame}");
            }
        }
    }
    println!("event differential cases={} per receive path", cases.len());
    println!("event diagnostic differences={diagnostic_differences}");
}

#[test]
fn filter_selection_and_malformed_fields_match_owned_decoder() {
    let cases = vec![
        json!({}),
        json!({"kinds": [1], "limit": 10, "#t": ["rust"]}),
        json!({"authors": ["00".repeat(32)], "since": 1, "until": 20}),
        Value::Null,
        json!([]),
        json!(true),
        json!({"kinds": "bad"}),
        json!({"limit": -1}),
        json!({"since": "bad"}),
        json!({"authors": ["bad"]}),
        json!({"ids": ["bad"]}),
        json!({"#t": 12}),
        json!({"kinds": [65536]}),
        json!({"kinds": [1], "extension": {"nested": [null, true]}}),
    ];
    let mut diagnostic_differences = 0;
    for value in &cases {
        let old = serde_json::from_value::<Filter>(value.clone());
        let new = actual::service_filter(value);
        if let (Err(new), Err(old)) = (&new, &old) {
            if new.to_string() != old.to_string() {
                diagnostic_differences += 1;
                println!("filter diagnostic for {value}: owned={old}; borrowed={new}");
            }
        }
        assert_eq!(new.is_ok(), old.is_ok(), "{value}");
        if let (Ok(new), Ok(old)) = (new, old) {
            assert_eq!(new, old);
        }
    }
    let old: Vec<Filter> = cases
        .iter()
        .filter_map(|v| serde_json::from_value(v.clone()).ok())
        .collect();
    let new: Vec<Filter> = cases
        .iter()
        .filter_map(|v| actual::service_filter(v).ok())
        .collect();
    assert_eq!(new, old);
    println!("filter differential cases={}", cases.len());
    println!("filter diagnostic differences={diagnostic_differences}");
}
