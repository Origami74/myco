//! Characterization: these cases preserve existing behavior (not new features).
use super::*;
use serde_json::{json, Value};

#[test]
fn event_empty_and_escaped_content_preserves_all_fields() {
    for content in ["", "quote\" slash\\ newline\n tab\t null\0 雪 🦀"] {
        let event = event(content);
        let expected = json!(["EVENT", &event]);
        let frame = event_frame(Box::new(event.clone()));
        let parsed: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(parsed, expected);
        let decoded: nostr::Event = serde_json::from_value(parsed[1].clone()).unwrap();
        assert_eq!(decoded, event);
        decoded.verify().unwrap();
    }
}

#[test]
fn req_empty_single_multiple_escaped_and_custom_filters_preserve_semantics() {
    let custom: nostr::Filter = serde_json::from_value(json!({
        "ids": ["1111111111111111111111111111111111111111111111111111111111111111"],
        "authors": ["2222222222222222222222222222222222222222222222222222222222222222"],
        "kinds": [1, 30023], "since": 123, "until": 456, "limit": 0,
        "search": "quote\" \\ \n 雪", "#z": ["custom", "\"\\\n"],
        "#d": ["id"], "#t": ["rust", "nostr"]
    }))
    .unwrap();
    for filters in [
        vec![],
        vec![nostr::Filter::new()],
        vec![custom.clone()],
        vec![nostr::Filter::new(), custom, nostr::Filter::new().limit(17)],
    ] {
        for sub in ["", "q0", "q\"\\\n雪"] {
            // Original actor's exact DOM policy, including filter_map.
            let mut req = vec![Value::from("REQ"), Value::from(sub)];
            req.extend(filters.iter().filter_map(|f| serde_json::to_value(f).ok()));
            let expected = Value::Array(req);
            let actual: Value =
                serde_json::from_str(&query_frame(sub.into(), filters.clone())).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(actual.as_array().unwrap().len(), filters.len() + 2);
        }
    }
}

#[test]
fn close_empty_and_escaped_subscription_preserves_semantics() {
    for sub in ["", "q1", "q\"\\\n雪"] {
        assert_eq!(
            serde_json::from_str::<Value>(&close_frame(sub.into())).unwrap(),
            json!(["CLOSE", sub])
        );
    }
}
