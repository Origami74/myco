use nostr::nips::nip19::ToBech32;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};

// Compile the actual production function, not a hand-maintained adapter copy.
include!(concat!(env!("OUT_DIR"), "/event_out.rs"));

fn signed(content: String) -> rustic_applesauce::Event {
    let event = EventBuilder::text_note(content)
        .sign_with_keys(&Keys::generate())
        .unwrap();
    wire(event)
}

fn wire(event: Event) -> rustic_applesauce::Event {
    serde_json::from_value(serde_json::to_value(event).unwrap()).unwrap()
}

// The pre-optimization implementation is the compatibility oracle, including
// its permissive parsing and numeric conversion (not just valid NIP-01 JSON).
fn legacy(event: rustic_applesauce::Event) -> Option<Event> {
    let event: Event = serde_json::to_value(event)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())?;
    event.verify().is_ok().then_some(event)
}

fn parity(event: rustic_applesauce::Event, accepted: bool) {
    let expected = legacy(event.clone());
    assert_eq!(expected.is_some(), accepted, "legacy fixture: {event:?}");
    assert_eq!(event_out(event), expected);
}

#[test]
fn owned_large_content_keeps_its_allocation() {
    let event = signed("owned relay content 🦀\n".repeat(65536));
    let pointer = event.content.as_ptr();
    let length = event.content.len();
    let converted = event_out(event).expect("valid signed event");
    assert_eq!(converted.content.len(), length);
    assert_eq!(
        converted.content.as_ptr(),
        pointer,
        "inbound conversion must move owned content, not serialize and reallocate it"
    );
}

#[test]
fn valid_diverse_tags_content_kinds_and_timestamps_match_legacy() {
    let tags = [
        vec!["p", "not-a-standardized-pubkey"],
        vec!["e", "arbitrary", "", "root", "extra"],
        vec![""],
        vec!["unknown", "雪 🦀", "\n\t\"\\\0"],
        vec!["t", "duplicate"],
        vec!["t", "duplicate"],
    ];
    for kind in [0, 1, 1059, 30023, u16::MAX] {
        for timestamp in [0, 1_700_000_000, u64::MAX] {
            let event = EventBuilder::new(Kind::from(kind), "\0\n\r\t\"\\ café 雪 🦀")
                .tags(
                    tags.iter()
                        .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
                )
                .custom_created_at(Timestamp::from(timestamp))
                .sign_with_keys(&Keys::generate())
                .unwrap();
            parity(wire(event), true);
        }
    }
    parity(signed(String::new()), true);
}

#[test]
fn overflowing_kinds_preserve_value_deserializer_truncation() {
    for raw_kind in [65536, 65537, 131073, u32::MAX as u64, u64::MAX] {
        let event = EventBuilder::new(Kind::from(raw_kind as u16), "overflow fixture")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let mut event = wire(event);
        event.kind = raw_kind;
        parity(event, true);
    }
    let mut event = signed("changed kind".into());
    event.kind = 65538; // Truncates to 2, not the signed kind 1.
    parity(event, false);
}

#[test]
fn malformed_identifiers_pubkeys_and_signatures_match_legacy() {
    let base = signed("malformed fields".into());
    for bad in [
        "".into(),
        "0".into(),
        "00".repeat(31),
        "00".repeat(33),
        "zz".repeat(32),
    ] {
        let mut event = base.clone();
        event.id = bad.clone();
        parity(event, false);
        let mut event = base.clone();
        event.pubkey = bad;
        parity(event, false);
    }
    for bad in [
        "".into(),
        "0".into(),
        "00".repeat(63),
        "00".repeat(65),
        "zz".repeat(64),
    ] {
        let mut event = base.clone();
        event.sig = bad;
        parity(event, false);
    }
}

#[test]
fn invalid_id_signature_content_pubkey_and_empty_tags_are_rejected() {
    let base = signed("verify both id and signature".into());
    let mut event = base.clone();
    event.id = "00".repeat(32);
    parity(event, false);
    let mut event = base.clone();
    event.sig = "00".repeat(64);
    // The ID is still correct: only signature verification can reject this.
    let parsed: Event = serde_json::from_value(serde_json::to_value(&event).unwrap()).unwrap();
    assert!(parsed.verify_id());
    parity(event, false);
    let mut event = base.clone();
    event.content.push('!');
    parity(event, false);
    let mut event = base.clone();
    event.pubkey = "ff".repeat(32);
    parity(event, false);
    let mut event = base;
    event.tags.push(vec![]);
    parity(event, false);
}

#[test]
fn accepted_identifier_encodings_are_not_narrowed_to_hex() {
    let base = signed("encodings".into());
    let id = nostr::EventId::parse(&base.id).unwrap();
    let key = nostr::PublicKey::parse(&base.pubkey).unwrap();
    for (id, pubkey) in [
        (base.id.to_uppercase(), base.pubkey.to_uppercase()),
        (id.to_bech32().unwrap(), key.to_bech32().unwrap()),
        (
            format!("nostr:{}", id.to_bech32().unwrap()),
            format!("nostr:{}", key.to_bech32().unwrap()),
        ),
    ] {
        let mut event = base.clone();
        event.id = id;
        event.pubkey = pubkey;
        event.sig = event.sig.to_uppercase();
        parity(event, true);
    }
}
