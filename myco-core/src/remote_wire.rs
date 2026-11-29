//! Borrowed NIP-01 frames for the custom backend, without a JSON DOM.
//!
//! `nostr::ClientMessage` borrows events, but its Serialize implementation
//! delegates to `as_value`, which materializes the same DOM we avoid here.

use nostr::{Event, Filter};
use serde::ser::{Serialize, SerializeSeq, Serializer};

struct Request<'a> {
    subscription: &'a str,
    filters: &'a [Filter],
}

impl Serialize for Request<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(2 + self.filters.len()))?;
        seq.serialize_element("REQ")?;
        seq.serialize_element(self.subscription)?;
        for filter in self.filters {
            seq.serialize_element(filter)?;
        }
        seq.end()
    }
}

pub(crate) fn request(subscription: &str, filters: &[Filter]) -> String {
    // Filter's concrete fields (including generic tags) are JSON-representable.
    // The old to_value(filter).ok() never omitted any representable Filter.
    serde_json::to_string(&Request {
        subscription,
        filters,
    })
    .expect("Filter serializes to JSON")
}

pub(crate) fn close(subscription: &str) -> String {
    serde_json::to_string(&("CLOSE", subscription)).expect("strings serialize to JSON")
}

pub(crate) fn event(event: &Event) -> String {
    // Event contains only JSON-representable fields, as in the previous json!.
    serde_json::to_string(&("EVENT", event)).expect("Event serializes to JSON")
}
