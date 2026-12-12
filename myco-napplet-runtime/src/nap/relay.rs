//! NAP-RELAY — reading and publishing Nostr events on the user's behalf.
//!
//! This is the domain where a napplet acts *as* the user, and the one place the
//! user key is used. The napplet never holds it: it describes an event, the
//! runtime fills in the identity, signs, and publishes. There is no path here
//! that returns key material and none that signs something the runtime did not
//! construct itself.
//!
//! ## What the napplet does not get to choose
//!
//! A publish template arrives from untrusted code, so the runtime owns the
//! fields that decide *who* published and *when*:
//!
//! - **`pubkey`** is always the user key. A napplet naming an author would be
//!   asking the runtime to forge one.
//! - **`created_at`** is always now. Accepting the napplet's would let it
//!   backdate an event into a conversation that has already happened, or
//!   postdate one to sit at the top of a feed indefinitely.
//! - **`id` and `sig`** are computed, never copied.
//!
//! Everything that is genuinely the napplet's message — `kind`, `content`,
//! `tags` — is taken as given. The runtime is a notary, not an editor.
//!
//! ## The grant is per call
//!
//! A `relay` grant covers publishing with no per-event prompt (D8), which means
//! a granted napplet can publish as you at will. That is why the install screen
//! says so in words, and why the grant is checked on every call rather than
//! cached at handshake — revoking it stops the next publish, not the next
//! launch.
//!
//! ## Interim: the kinds that reshape the user are refused
//!
//! Until the permission model has per-event prompts, `sign_template` refuses
//! the kinds that rewrite who the user *is* rather than what they say: kind 0
//! (profile), 3 (contacts), 5 (deletion) and 10000–19999 (the replaceable
//! range, kind 10002 among them). A napplet that could publish a kind 10002
//! under the default grant would make its own relay the user's newest relay
//! list, and every later outbox publish would fan the user's signed events to
//! it. The refusal is per call and surfaces as `ok: false` with the reason on
//! the `.result` frame, never silently. See `REFUSED_KINDS`.

use nostr::{Filter, Kind, Tag, Timestamp, UnsignedEvent};

use crate::dispatch::NapContext;
use crate::seams::{Direction, Envelope, RelayLane};

/// Kinds a napplet may not publish under the `relay` grant until per-event
/// prompts exist: profile (0), contacts (3) and deletion (5). The replaceable
/// range 10000–19999 (relay list 10002 among them) is refused as well, by
/// `kind_needs_a_prompt`. Interim policy pending the unified permission model;
/// the runtime's own first-use kind 0 / 10002 do not go through `sign_template`.
pub const REFUSED_KINDS: &[u16] = &[0, 3, 5];

/// Whether publishing `kind` as the user needs a prompt this build cannot show.
fn kind_needs_a_prompt(kind: u16) -> bool {
    REFUSED_KINDS.contains(&kind) || (10_000..=19_999).contains(&kind)
}

/// Handle an inbound `relay.*` message.
pub async fn handle(
    ctx: &NapContext,
    session: &mut crate::session::Session,
    message: &Envelope,
) -> Vec<Envelope> {
    match message.action() {
        "query" => vec![query(ctx, session, message).await],
        "publish" => vec![publish(ctx, session, message).await],
        "subscribe" => subscribe(ctx, session, message).await,
        "close" => {
            if let Some(sub_id) = message.field("subId").and_then(|v| v.as_str()) {
                session.unsubscribe(sub_id);
            }
            Vec::new()
        }
        "publishEncrypted" => vec![publish_encrypted(ctx, message).await],
        _ => Vec::new(),
    }
}

/// `relay.query` — collect stored events matching the filters.
///
/// "The shell queries its relay pool": this device's relay and the
/// configured relays when reachable — the policy plan — each bounded, merged
/// and deduplicated by id. No relay selection by author here; that is
/// NAP-OUTBOX's, and a napplet that wants it asks there.
///
/// The spec answers a query with one `relay.query.result`, so it cannot
/// stream; it answers early instead ([`crate::nap::QUERY_EARLY`]). A relay
/// that is down or slow costs the grace, not its timeout; what it finds
/// later is kept here for the next read. A napplet that wants every relay's
/// answer as it comes subscribes.
///
/// No `incomplete` here: NAP-RELAY's `relay.query.result` is `id`, `events`
/// and an optional `error`, and the shim hands the napplet the events alone,
/// so a field outside the spec would reach nobody. `outbox.query` has it.
async fn query(
    ctx: &NapContext,
    session: &crate::session::Session,
    message: &Envelope,
) -> Envelope {
    let filters = match filters_from(message) {
        Ok(filters) => filters,
        Err(e) => return message.to_error(e),
    };

    let lanes = pool_lanes(ctx).await;
    let answers = ctx
        .lanes
        .query_early(
            &lanes,
            &filters,
            POOL_QUERY_TIMEOUT,
            crate::nap::QUERY_EARLY,
            &session.work(),
        )
        .await;
    let mut all: Vec<nostr::Event> = Vec::new();
    let mut reached_any = false;
    for (_, events) in answers {
        let Some(events) = events else { continue };
        reached_any = true;
        all.extend(events);
    }
    if !reached_any {
        return message.to_error("query failed: no relay answered");
    }
    let events = crate::nap::newest_per_slot(all);
    let results: Vec<serde_json::Value> = events.iter().map(result_of).collect();
    message
        .to_result()
        .with_field("events", serde_json::Value::Array(results))
}

/// How long a pool query waits for its lanes. The local lane answers at once;
/// this bounds the internet ones.
const POOL_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The shell's relay pool as lanes: the policy plan, which always starts with
/// the local relay.
async fn pool_lanes(ctx: &NapContext) -> Vec<RelayLane> {
    let mut lanes = vec![RelayLane::Local];
    for lane in ctx.outbox.plan(Direction::Read, &[]).await.lanes {
        if !lanes.contains(&lane) {
            lanes.push(lane);
        }
    }
    lanes
}

/// `relay.subscribe` — register the subscription, deliver what is stored, then
/// EOSE; and pull the rest of the pool into the local relay behind it.
///
/// Registering is the part that makes it a subscription rather than a query
/// wearing the name. Everything the relay already holds goes out first, which
/// is what a napplet rendering a feed waits on; everything arriving afterwards
/// is matched against the registered filters and pushed, whether it was
/// published on this device, carried here from a peer, or pulled from a relay
/// in the pool — the pull lands in the local relay, and the local relay is
/// what delivers. `EOSE` therefore marks the end of *this device's* backlog.
///
/// A top-level `relay` field targets one relay instead of the pool (NIP-29
/// groups are the spec's example). That is how the vendored shim sends it
/// (`subscribe5` spreads `options.relay` to the top of the frame and never
/// sends `options`); `options.relay` is read as a fallback for a client that
/// spells it the other way. It is validated like any napplet-named relay,
/// and the local backlog is skipped — the napplet asked for that relay's
/// view.
///
/// Every refusal after the `subId` is known goes out as `relay.closed` with
/// that id and a reason: it is the one frame the shim's `subscribe5` listens
/// for, so a `.result` carrying an error would be dropped on the floor and
/// the napplet's listener would wait for the page's life. A frame with no
/// `subId` has nothing to close and keeps the generic error.
///
/// The filters are registered **before** the stored events are read, so an
/// event that lands between the two is delivered by the live path rather than
/// falling through the gap between them. A napplet may see it twice; Nostr
/// subscriptions are at-least-once and a duplicate id is something every client
/// already handles, whereas a missed event is invisible.
async fn subscribe(
    ctx: &NapContext,
    session: &mut crate::session::Session,
    message: &Envelope,
) -> Vec<Envelope> {
    let sub_id = match message.field("subId").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => return vec![message.to_error("subscribe needs a subId")],
    };

    let filters = match filters_from(message) {
        Ok(filters) => filters,
        Err(e) => {
            return vec![Envelope::new("relay.closed")
                .with_field("subId", sub_id)
                .with_field("reason", e)]
        }
    };

    // A named relay, or the pool. The shim sends `relay` at the top level;
    // `options.relay` is the fallback spelling.
    let named = message.field("relay").and_then(|v| v.as_str()).or_else(|| {
        message
            .field("options")
            .and_then(|o| o.get("relay"))
            .and_then(|v| v.as_str())
    });
    // A `neighborhood:` address is the host's, not a lane: caught before
    // validation, which would refuse its scheme (NAP-NEIGHBOR).
    if let Some(addr) = named.filter(|u| crate::nap::neighbor::address::is_address(u)) {
        let addr = addr.to_string();
        return crate::nap::neighbor::route::subscribe(ctx, session, &sub_id, filters, &addr).await;
    }
    let target = match named {
        Some(url) => match crate::nap::outbox::validate_relay_url(url) {
            Ok(lane) => Some(lane),
            Err(e) => {
                return vec![Envelope::new("relay.closed")
                    .with_field("subId", sub_id)
                    .with_field("reason", e)]
            }
        },
        None => None,
    };

    // A named relay skips the local backlog — the napplet asked for that
    // relay's view — but the subscription is registered either way, since the
    // pull lands in the local relay and is delivered from there.
    let named_relay = target.is_some();
    let mut out = match target {
        Some(_) => {
            if let Err(reason) = session.subscribe(sub_id.clone(), filters.clone()) {
                return vec![Envelope::new("relay.closed")
                    .with_field("subId", sub_id)
                    .with_field("reason", reason)];
            }
            Vec::new()
        }
        None => {
            // The backlog's end follows the backlog, streamed or not.
            let eose = Envelope::new("relay.eose").with_field("subId", sub_id.clone());
            match crate::nap::open_subscription(
                ctx,
                session,
                "relay",
                &sub_id,
                &filters,
                vec![eose],
            )
            .await
            {
                Ok(backlog) => backlog,
                Err(reason) => {
                    return vec![Envelope::new("relay.closed")
                        .with_field("subId", sub_id)
                        .with_field("reason", reason)]
                }
            }
        }
    };

    let remote: Vec<RelayLane> = match target {
        Some(lane) => vec![lane],
        None => pool_lanes(ctx)
            .await
            .into_iter()
            .filter(|l| *l != RelayLane::Local)
            .collect(),
    };
    if !remote.is_empty() {
        let scope = session.sub_work("relay", &sub_id);
        if let Err(e) = ctx.lanes.pull_into_local(&remote, &filters, &scope).await {
            tracing::warn!(sub_id, error = %e, "relay pool pull could not be started");
        }
    }

    // A named relay has no local backlog: its `eose` is said here.
    if named_relay {
        out.push(Envelope::new("relay.eose").with_field("subId", sub_id));
    }
    out
}

/// `relay.publish` — sign the napplet's template as the user, and store it;
/// or, given an event it was delivered, keep it and send it on as it is.
async fn publish(
    ctx: &NapContext,
    session: &crate::session::Session,
    message: &Envelope,
) -> Envelope {
    let (signed, as_is) = match signed_or_template(ctx, session, message, true).await {
        Ok(event) => event,
        Err(e) => return failed(message, e),
    };

    // Accepted, not merely stored: this is what wakes local subscriptions and
    // hands the event to the relay pool. The pool, not the mesh — sharing
    // with people nearby is NAP-NEIGHBOR's, behind its own grant.
    let sent = if as_is {
        ctx.sink.rebroadcast(signed.clone()).await
    } else {
        ctx.sink.accept(signed.clone()).await
    };
    if let Err(e) = sent {
        return failed(message, format!("could not publish: {e}"));
    }

    let id = signed.id.to_hex();
    tracing::info!(kind = %signed.kind.as_u16(), event = %id, "napplet published");
    message
        .to_result()
        .with_field("ok", true)
        .with_field("event", event_json(&signed))
        .with_field("eventId", id)
}

/// `relay.publishEncrypted` — encrypt the template's `content` to the user
/// (NIP-44), sign and publish it.
///
/// The recipient must be the user: this is private storage, not messaging
/// (see [`crate::nap::encrypted`]). NIP-04 is refused rather than quietly
/// upgraded, so a napplet asking for it learns it did not get it.
///
/// The result carries the event as published. The host reveals it on the way
/// out, like any delivery, so the napplet reads back what it wrote.
async fn publish_encrypted(ctx: &NapContext, message: &Envelope) -> Envelope {
    match message.field("encryption").and_then(|v| v.as_str()) {
        None | Some("nip44") => {}
        Some(other) => {
            return failed(
                message,
                format!("encryption `{other}` is not offered; use nip44"),
            )
        }
    }
    let Ok(user) = ctx.signer.public_key().await else {
        return failed(message, "there is no user key on this device yet");
    };
    let recipient = message.field("recipient").and_then(|v| v.as_str());
    if recipient != Some(user.to_hex().as_str()) {
        return failed(
            message,
            "encrypted events can only be encrypted to the user for now",
        );
    }

    let mut template = match parse_template(message) {
        Ok(template) => template,
        Err(e) => return failed(message, e),
    };
    template.content = match ctx.signer.nip44_encrypt(&user, &template.content).await {
        Ok(ciphertext) => ciphertext,
        Err(e) => return failed(message, format!("could not encrypt: {e}")),
    };
    let signed = match sign_parsed(ctx, template).await {
        Ok(event) => event,
        Err(e) => return failed(message, e),
    };
    if let Err(e) = ctx.sink.accept(signed.clone()).await {
        return failed(message, format!("could not publish: {e}"));
    }

    let id = signed.id.to_hex();
    tracing::info!(kind = %signed.kind.as_u16(), event = %id, "napplet published encrypted");
    message
        .to_result()
        .with_field("ok", true)
        .with_field("event", event_json(&signed))
        .with_field("eventId", id)
}

/// Sign the `event` template on `message` as the user.
///
/// Shared with NAP-OUTBOX and NAP-LOCAL, whose templates are NAP-RELAY's
/// `EventTemplate` by declared wire dependency — one parser, so the
/// domains cannot disagree about what a napplet may and may not set. The rules
/// are the module's: `kind`, `content` and `tags` are the napplet's; `pubkey`,
/// `created_at`, `id` and `sig` are the runtime's — and the kinds in
/// `REFUSED_KINDS` and the 1xxxx replaceable range are refused outright
/// (interim, see the module docs).
pub(crate) async fn sign_template(
    ctx: &NapContext,
    message: &Envelope,
) -> Result<nostr::Event, String> {
    let template = parse_template(message)?;
    sign_parsed(ctx, template).await
}

/// A napplet's event template, read and checked: what it may set, and nothing
/// it may not.
pub(crate) struct Template {
    pub kind: Kind,
    pub content: String,
    pub tags: Vec<Tag>,
}

/// Read the `event` template on `message` under the module's rules.
pub(crate) fn parse_template(message: &Envelope) -> Result<Template, String> {
    let Some(template) = message.field("event").and_then(|v| v.as_object()) else {
        return Err("publish needs an event template".to_string());
    };

    let kind = match template.get("kind").and_then(|v| v.as_u64()) {
        Some(kind) if kind <= u16::MAX as u64 => kind as u16,
        _ => return Err("the event template needs a kind".to_string()),
    };
    if kind_needs_a_prompt(kind) {
        return Err(format!(
            "kind {kind} rewrites the user's profile, contacts, relay list or deletes their \
             events; not allowed under the relay grant until per-event prompts exist"
        ));
    }
    let kind = Kind::from(kind);
    let content = template
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let mut tags = Vec::new();
    if let Some(raw) = template.get("tags").and_then(|v| v.as_array()) {
        for entry in raw {
            let Some(parts) = entry.as_array() else {
                return Err("every tag must be an array of strings".to_string());
            };
            let mut values = Vec::with_capacity(parts.len());
            for part in parts {
                match part.as_str() {
                    Some(s) => values.push(s.to_string()),
                    None => return Err("every tag value must be a string".to_string()),
                }
            }
            match Tag::parse(values) {
                Ok(tag) => tags.push(tag),
                Err(e) => return Err(format!("unusable tag: {e}")),
            }
        }
    }
    Ok(Template {
        kind,
        content,
        tags,
    })
}

/// Sign a checked template as the user, now.
pub(crate) async fn sign_parsed(
    ctx: &NapContext,
    template: Template,
) -> Result<nostr::Event, String> {
    let Ok(pubkey) = ctx.signer.public_key().await else {
        return Err("there is no user key on this device yet".to_string());
    };

    // The runtime owns author and time; the napplet owns the message.
    let unsigned = UnsignedEvent::new(
        pubkey,
        Timestamp::now(),
        template.kind,
        template.tags,
        template.content,
    );

    ctx.signer
        .sign(unsigned)
        .await
        .map_err(|e| format!("could not sign: {e}"))
}

/// Whether a publish's `event` is an already-signed event rather than a
/// template. Signed means a real signature: a draft some libraries emit with
/// `"sig": ""` or `null` is still a template.
pub(crate) fn carries_signed_event(message: &Envelope) -> bool {
    message
        .field("event")
        .and_then(|v| v.get("sig"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
}

/// The event a publish carries: the napplet's template signed as the user,
/// or — when the `event` field is already a signed event (it has a `sig`) —
/// that event **as it is** (NAP-LOCAL, `docs/design/napplet/NAP-LOCAL.md`).
///
/// An event published as it is must verify, and must have been delivered to
/// this napplet: a napplet passes on what it was shown, never an event it got
/// from nowhere. That holds for the user's own events too. A signed event is
/// never re-signed as a template — that would put the user's name on someone
/// else's words. The kinds refused under the grant stay refused either way.
///
/// A NIP-70 protected event (`["-"]`) is only ever **kept** as it is, never
/// sent on: its author asked that no one but they publish it to a relay. `outward` says whether this publish sends.
///
/// Returns the event and whether it arrived signed.
pub(crate) async fn signed_or_template(
    ctx: &NapContext,
    session: &crate::session::Session,
    message: &Envelope,
    outward: bool,
) -> Result<(nostr::Event, bool), String> {
    let Some(raw @ serde_json::Value::Object(_)) = message.field("event") else {
        return Err("publish needs an event template".to_string());
    };
    if !carries_signed_event(message) {
        return sign_template(ctx, message).await.map(|e| (e, false));
    }
    let event = <nostr::Event as serde::Deserialize>::deserialize(raw)
        .map_err(|e| format!("not a signed event: {e}"))?;
    if event.verify().is_err() {
        return Err("the event's signature does not verify".to_string());
    }
    if kind_needs_a_prompt(event.kind.as_u16()) {
        return Err(format!(
            "kind {} is not allowed under the relay grant until per-event prompts exist",
            event.kind.as_u16()
        ));
    }
    if !session.was_delivered(&event.id) {
        return Err(
            "only an event delivered to this napplet can be published as it is".to_string(),
        );
    }
    if outward && event.tags.iter().any(|t| t.as_slice() == ["-"]) {
        return Err(
            "a protected event (NIP-70) can be kept here but not sent on by anyone but its author"
                .to_string(),
        );
    }
    Ok((event, true))
}

/// An event as the JSON a napplet reads.
///
/// Built straight from the event's fields: never printed to a string and
/// parsed back, which on a backlog of long-form articles cost more than the
/// store read itself.
pub(crate) fn event_json(event: &nostr::Event) -> serde_json::Value {
    serde_json::to_value(event).unwrap_or(serde_json::Value::Null)
}

/// The `relay.event` frames a session should receive for an arriving event.
///
/// Called for every event this device accepts — its own publishes and anything
/// carried here from a peer — so a napplet's subscription behaves the same
/// whichever side of the mesh the event came from. Empty when nothing matches,
/// which is the common case and deliberately cheap.
pub fn deliveries_for(session: &crate::session::Session, event: &nostr::Event) -> Vec<Envelope> {
    crate::nap::deliveries_in(session, "relay", event)
}

/// A publish failure, in the shape NAP-RELAY gives it: `ok` false beside the
/// reason, so a napplet reads one field to branch on.
fn failed(message: &Envelope, error: impl Into<String>) -> Envelope {
    message
        .to_result()
        .with_field("ok", false)
        .with_field("error", error.into())
}

/// A `RelayEventResult`: the raw event, and no sidecar we can honestly fill in.
pub(crate) fn result_of(event: &nostr::Event) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    out.insert("event".into(), event_json(event));
    serde_json::Value::Object(out)
}

/// The most events one filter brings a napplet from this phone's own store:
/// a `limit` left out or set higher is this, the cap relays commonly keep.
pub const MAX_QUERY_LIMIT: usize = 500;

/// `filters` as a napplet's read of this phone's store runs them: each held
/// to [`MAX_QUERY_LIMIT`].
pub fn capped(filters: &[Filter]) -> Vec<Filter> {
    filters
        .iter()
        .map(|f| {
            let limit = f.limit.map_or(MAX_QUERY_LIMIT, |l| l.min(MAX_QUERY_LIMIT));
            f.clone().limit(limit)
        })
        .collect()
}

/// The `filters` field, as NIP-01 filters.
///
/// Filters come from untrusted code, so an unreadable one is refused rather
/// than quietly dropped — a napplet that asked for something specific and got
/// everything, or nothing, would have no way to tell.
pub(crate) fn filters_from(message: &Envelope) -> Result<Vec<Filter>, String> {
    let Some(raw) = message.field("filters") else {
        return Err("this call needs filters".to_string());
    };
    // One filter or a list of them; the spec allows both.
    let list = match raw {
        serde_json::Value::Array(items) => items.as_slice(),
        object @ serde_json::Value::Object(_) => std::slice::from_ref(object),
        _ => return Err("filters must be an object or a list of objects".to_string()),
    };

    let mut out = Vec::with_capacity(list.len());
    for item in list {
        match <Filter as serde::Deserialize>::deserialize(item) {
            Ok(filter) => out.push(filter),
            Err(e) => return Err(format!("unreadable filter: {e}")),
        }
    }
    if out.is_empty() {
        return Err("this call needs at least one filter".to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::dispatch;
    use crate::session::{NappletIdentity, Session};
    use crate::testing::test_context;
    use nostr::{EventBuilder, Keys};
    use serde_json::json;

    #[tokio::test]
    async fn filter_errors_keep_query_and_subscription_wire_semantics() {
        let (ctx, _) = test_context();
        for raw in super::filter_borrow_tests::cases() {
            let mut query = Envelope::new("relay.query").with_id("correlation");
            if let Some(raw) = raw {
                query = query.with_field("filters", raw);
            }
            let Err(reason) = super::filter_borrow_tests::baseline(&query) else {
                continue;
            };
            assert_eq!(
                call(&ctx, query.clone()).await,
                vec![query.to_error(&reason)]
            );
            let mut subscribe = query;
            subscribe.msg_type = "relay.subscribe".to_string();
            assert_eq!(
                call(&ctx, subscribe.clone()).await,
                vec![subscribe.to_error("subscribe needs a subId")]
            );
            subscribe = subscribe.with_field("subId", "bad-filters");
            assert_eq!(
                call(&ctx, subscribe).await,
                vec![Envelope::new("relay.closed")
                    .with_field("subId", "bad-filters")
                    .with_field("reason", reason)]
            );
        }
    }

    #[tokio::test]
    async fn object_and_singleton_filter_dispatch_have_identical_outputs() {
        let (ctx, _) = test_context();
        let event = EventBuilder::text_note("matching event")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        ctx.relay.publish(event).await.unwrap();
        for raw in [
            json!({}),
            json!({"kinds": [1]}),
            json!({"kinds": [7]}),
            json!({"kinds": [1], "ignored": {"nested": ["unused"]}}),
        ] {
            for action in ["relay.query", "relay.subscribe"] {
                let object = Envelope::new(action)
                    .with_id("same")
                    .with_field("subId", "same")
                    .with_field("filters", raw.clone());
                let array = object.clone().with_field("filters", json!([raw]));
                let object_reply = call(&ctx, object).await;
                assert_eq!(object_reply, call(&ctx, array).await);
                assert!(object_reply.iter().all(
                    |reply| reply.field("error").is_none() && reply.msg_type != "relay.closed"
                ));
            }
        }
    }

    fn granted() -> Session {
        let mut s = Session::new(NappletIdentity::new("chat", "aggregate"), ["relay"]);
        s.on_ready();
        s
    }

    async fn call(ctx: &NapContext, envelope: Envelope) -> Vec<Envelope> {
        dispatch(ctx, &mut granted(), &envelope)
            .await
            .envelopes()
            .to_vec()
    }

    /// Deliver `event` to `session` the way a napplet comes by one: through
    /// a query answer.
    async fn deliver(ctx: &NapContext, session: &mut Session, event: &nostr::Event) {
        ctx.relay.publish(event.clone()).await.unwrap();
        let q = Envelope::new("relay.query")
            .with_id("q")
            .with_field("filters", json!({"ids": [event.id.to_hex()]}));
        dispatch(ctx, session, &q).await;
    }

    /// A delivered event goes out through the rebroadcast door as it is; an
    /// undelivered or protected one is refused, and a `sig` that is empty
    /// leaves a template a template.
    #[tokio::test]
    async fn a_delivered_event_is_published_as_it_is() {
        let (mut ctx, _signer) = test_context();
        let sink = std::sync::Arc::new(crate::testing::RecordingSink::new());
        ctx.sink = sink.clone();
        let mut s = granted();
        let theirs = EventBuilder::text_note("pass me on")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        deliver(&ctx, &mut s, &theirs).await;
        let publish = |event: serde_json::Value| {
            Envelope::new("relay.publish")
                .with_id("p")
                .with_field("event", event)
        };

        let out = dispatch(&ctx, &mut s, &publish(event_json(&theirs))).await;
        let r = serde_json::to_value(&out.envelopes()[0]).unwrap();
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(sink.calls(), vec![("rebroadcast", theirs.id)]);

        let unseen = EventBuilder::text_note("never shown")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let out = dispatch(&ctx, &mut s, &publish(event_json(&unseen))).await;
        assert_eq!(out.envelopes()[0].field("ok"), Some(&json!(false)));

        let protected = EventBuilder::text_note("only I may publish this")
            .tags([nostr::Tag::protected()])
            .sign_with_keys(&Keys::generate())
            .unwrap();
        deliver(&ctx, &mut s, &protected).await;
        let out = dispatch(&ctx, &mut s, &publish(event_json(&protected))).await;
        let r = serde_json::to_value(&out.envelopes()[0]).unwrap();
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap().contains("protected"));

        let out = dispatch(
            &ctx,
            &mut s,
            &publish(json!({"kind": 1, "content": "draft", "sig": ""})),
        )
        .await;
        assert_eq!(out.envelopes()[0].field("ok"), Some(&json!(true)));
        assert_eq!(
            sink.calls().last().unwrap().0,
            "accept",
            "a draft was not signed"
        );
    }

    /// What a live subscription delivers counts too.
    #[tokio::test]
    async fn a_live_delivery_counts_as_delivered() {
        let (ctx, _signer) = test_context();
        let mut s = granted();
        let sub = Envelope::new("relay.subscribe")
            .with_id("s")
            .with_field("subId", "live")
            .with_field("filters", json!([{"kinds": [1]}]));
        dispatch(&ctx, &mut s, &sub).await;
        let arriving = EventBuilder::text_note("arrived later")
            .sign_with_keys(&Keys::generate())
            .unwrap();
        assert!(!s.was_delivered(&arriving.id));
        assert!(!crate::nap::deliveries_for(&s, &arriving).is_empty());
        assert!(s.was_delivered(&arriving.id));
    }

    #[tokio::test]
    async fn publishes_as_the_user_and_stores_the_event() {
        let (ctx, signer) = test_context();
        let out = call(
            &ctx,
            Envelope::new("relay.publish").with_id("b2").with_field(
                "event",
                json!({"kind": 1, "content": "hello world", "tags": [["t", "myco"]]}),
            ),
        )
        .await;

        assert_eq!(out.len(), 1);
        let reply = &out[0];
        assert_eq!(reply.msg_type, "relay.publish.result");
        assert_eq!(reply.id.as_deref(), Some("b2"));
        assert_eq!(reply.field("ok").unwrap(), &json!(true));

        let event = reply.field("event").unwrap();
        assert_eq!(event["content"], "hello world");
        assert_eq!(event["kind"], 1);
        assert_eq!(event["tags"], json!([["t", "myco"]]));
        // Signed as the user, by the runtime.
        assert_eq!(event["pubkey"], json!(signer.public_key().to_hex()));
        assert!(!event["sig"].as_str().unwrap().is_empty());
        assert_eq!(reply.field("eventId").unwrap(), &event["id"]);

        // And it is actually in the relay, not merely signed.
        let stored = ctx
            .relay
            .query(&[Filter::new().author(signer.public_key())])
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].content, "hello world");
    }

    /// The napplet writes the message; the runtime writes who and when. A
    /// template naming another author, or a time of its choosing, must not
    /// carry through — that is forgery with extra steps.
    #[tokio::test]
    async fn the_napplet_cannot_choose_the_author_or_the_time() {
        let (ctx, signer) = test_context();
        let impostor = Keys::generate();
        let long_ago = 1_000_000_000u64;

        let out = call(
            &ctx,
            Envelope::new("relay.publish").with_id("b2").with_field(
                "event",
                json!({
                    "kind": 1,
                    "content": "not mine",
                    "tags": [],
                    "pubkey": impostor.public_key().to_hex(),
                    "created_at": long_ago,
                    "id": "0".repeat(64),
                    "sig": "0".repeat(128),
                }),
            ),
        )
        .await;

        // A `sig` makes it a signed event, published as it is or not at all
        // (NAP-LOCAL) — and this one does not verify. Never re-signed as the
        // user, which would put their name on the napplet's forgery.
        assert_eq!(out[0].field("ok"), Some(&json!(false)));
        assert!(ctx.relay.query(&[Filter::new()]).await.unwrap().is_empty());

        // Without the `sig`, the runtime still writes who and when.
        let out = call(
            &ctx,
            Envelope::new("relay.publish").with_id("b3").with_field(
                "event",
                json!({
                    "kind": 1,
                    "content": "not mine",
                    "pubkey": impostor.public_key().to_hex(),
                    "created_at": long_ago,
                }),
            ),
        )
        .await;
        let event = out[0].field("event").unwrap();
        assert_eq!(event["pubkey"], json!(signer.public_key().to_hex()));
        assert!(
            event["created_at"].as_u64().unwrap() > long_ago,
            "the napplet backdated its event"
        );
    }

    #[tokio::test]
    async fn queries_return_stored_events() {
        let (ctx, _signer) = test_context();
        let author = Keys::generate();
        let note = EventBuilder::text_note("stored already")
            .sign_with_keys(&author)
            .unwrap();
        ctx.relay.publish(note).await.unwrap();

        let out = call(
            &ctx,
            Envelope::new("relay.query")
                .with_id("c3")
                .with_field("filters", json!([{"kinds": [1], "limit": 10}])),
        )
        .await;

        assert_eq!(out[0].msg_type, "relay.query.result");
        let events = out[0].field("events").unwrap().as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"]["content"], "stored already");
    }

    /// Subscribe delivers what the relay holds, then EOSE — the shape a napplet
    /// waits on before it renders.
    #[tokio::test]
    async fn subscribe_delivers_then_reaches_eose() {
        let (ctx, _signer) = test_context();
        // Two authors, because the in-memory relay keeps one slot per
        // (kind, author) — two notes from one author would overwrite.
        for content in ["one", "two"] {
            let note = EventBuilder::text_note(content)
                .sign_with_keys(&Keys::generate())
                .unwrap();
            ctx.relay.publish(note).await.unwrap();
        }

        let out = call(
            &ctx,
            Envelope::new("relay.subscribe")
                .with_id("a1")
                .with_field("subId", "sub-1")
                .with_field("filters", json!([{"kinds": [1]}])),
        )
        .await;

        let (events, rest): (Vec<_>, Vec<_>) =
            out.iter().partition(|e| e.msg_type == "relay.event");
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.field("subId").unwrap() == "sub-1"));
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].msg_type, "relay.eose");
        assert_eq!(rest[0].field("subId").unwrap(), "sub-1");
    }

    /// "The shell queries its relay pool": a query reaches the configured
    /// relays as well as the local one, and the same event on both is one
    /// result.
    #[tokio::test]
    async fn query_reads_the_whole_pool_and_dedupes() {
        use crate::seams::RelayBackend as _;
        use crate::testing::test_context_with_outbox;

        let (ctx, fx, _signer) = test_context_with_outbox();
        fx.set_fallback(&["wss://pool-a.example", "wss://pool-b.example"]);
        let keys = Keys::generate();
        let local_only = EventBuilder::text_note("here")
            .sign_with_keys(&keys)
            .unwrap();
        let everywhere = EventBuilder::text_note("everywhere")
            .sign_with_keys(&keys)
            .unwrap();
        let remote_only = EventBuilder::text_note("out there")
            .sign_with_keys(&keys)
            .unwrap();
        ctx.relay.publish(local_only.clone()).await.unwrap();
        ctx.relay.publish(everywhere.clone()).await.unwrap();
        fx.relay("wss://pool-a.example")
            .publish(everywhere.clone())
            .await
            .unwrap();
        fx.relay("wss://pool-b.example")
            .publish(remote_only.clone())
            .await
            .unwrap();

        let mut s = granted();
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("relay.query")
                .with_id("q1")
                .with_field("filters", json!({"kinds": [1]})),
        )
        .await
        .envelopes()
        .to_vec();
        let r = serde_json::to_value(&out[0]).unwrap();
        let ids: std::collections::BTreeSet<String> = r["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["event"]["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            ids,
            [&local_only, &everywhere, &remote_only]
                .iter()
                .map(|e| e.id.to_hex())
                .collect()
        );
        assert_eq!(
            r["events"].as_array().unwrap().len(),
            3,
            "a duplicate slipped through"
        );
        let asked = fx.queried();
        assert!(asked.contains(&RelayLane::Local));
        assert!(asked.contains(&RelayLane::Internet {
            url: "wss://pool-a.example".into()
        }));
    }

    /// A subscription answers the local backlog, then pulls the rest of the
    /// pool into the local relay; a named `relay` — top-level, as the shim
    /// sends it — pulls that relay alone and skips the local backlog. The
    /// `options.relay` spelling is accepted too.
    #[tokio::test]
    async fn subscribe_pulls_the_pool_or_the_named_relay() {
        use crate::testing::test_context_with_outbox;

        let (ctx, fx, _signer) = test_context_with_outbox();
        fx.set_fallback(&["wss://pool.example"]);
        let keys = Keys::generate();
        let stored = EventBuilder::text_note("stored")
            .sign_with_keys(&keys)
            .unwrap();
        ctx.relay.publish(stored.clone()).await.unwrap();

        let mut s = granted();
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("relay.subscribe")
                .with_id("s1")
                .with_field("subId", "pool")
                .with_field("filters", json!({"kinds": [1]})),
        )
        .await
        .envelopes()
        .to_vec();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg_type, "relay.event");
        assert_eq!(out[1].msg_type, "relay.eose");
        let pulled = fx.pulled();
        assert_eq!(pulled.len(), 1);
        assert_eq!(
            pulled[0].0,
            vec![RelayLane::Internet {
                url: "wss://pool.example".into()
            }],
            "the local lane is answered directly, not pulled"
        );

        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("relay.subscribe")
                .with_id("s2")
                .with_field("subId", "group")
                .with_field("filters", json!({"kinds": [9]}))
                .with_field("relay", "wss://groups.example"),
        )
        .await
        .envelopes()
        .to_vec();
        assert_eq!(out.len(), 1, "a named relay skips the local backlog");
        assert_eq!(out[0].msg_type, "relay.eose");
        let pulled = fx.pulled();
        assert_eq!(pulled.len(), 2);
        assert_eq!(
            pulled[1].0,
            vec![RelayLane::Internet {
                url: "wss://groups.example".into()
            }]
        );

        // The other spelling still targets the named relay.
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("relay.subscribe")
                .with_id("s2b")
                .with_field("subId", "group-options")
                .with_field("filters", json!({"kinds": [9]}))
                .with_field("options", json!({"relay": "wss://other-groups.example"})),
        )
        .await
        .envelopes()
        .to_vec();
        assert_eq!(out.len(), 1, "options.relay skips the local backlog too");
        assert_eq!(out[0].msg_type, "relay.eose");
        let pulled = fx.pulled();
        assert_eq!(pulled.len(), 3);
        assert_eq!(
            pulled[2].0,
            vec![RelayLane::Internet {
                url: "wss://other-groups.example".into()
            }]
        );

        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("relay.subscribe")
                .with_id("s3")
                .with_field("subId", "bad")
                .with_field("filters", json!({"kinds": [9]}))
                .with_field("relay", "ws://127.0.0.1:4870"),
        )
        .await
        .envelopes()
        .to_vec();
        assert_eq!(out[0].msg_type, "relay.closed");
        assert_eq!(
            s.subscription_count(),
            3,
            "a refused subscribe was registered"
        );
    }

    /// An unreadable filter closes the subscription on the frame the shim
    /// listens for, carrying the id it asked with; nothing is registered.
    /// A `.result` with an error would be dropped by `subscribe5` and leave
    /// its listener waiting forever — L1 of the PR #52 review.
    #[tokio::test]
    async fn a_bad_filter_closes_the_subscription() {
        let (ctx, _signer) = test_context();
        let mut s = granted();

        for filters in [json!("everything"), json!([]), json!([{"kinds": "one"}])] {
            let out = dispatch(
                &ctx,
                &mut s,
                &Envelope::new("relay.subscribe")
                    .with_id("s1")
                    .with_field("subId", "sub-bad")
                    .with_field("filters", filters.clone()),
            )
            .await
            .envelopes()
            .to_vec();
            assert_eq!(out.len(), 1, "{filters}");
            assert_eq!(out[0].msg_type, "relay.closed", "{filters}");
            assert_eq!(out[0].field("subId").unwrap(), "sub-bad", "{filters}");
            assert!(
                out[0]
                    .field("reason")
                    .and_then(|v| v.as_str())
                    .is_some_and(|r| !r.is_empty()),
                "{filters}: no reason given"
            );
            assert_eq!(s.subscription_count(), 0, "{filters}: registered anyway");
        }

        // No filters at all, the same way.
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("relay.subscribe")
                .with_id("s2")
                .with_field("subId", "sub-none"),
        )
        .await
        .envelopes()
        .to_vec();
        assert_eq!(out[0].msg_type, "relay.closed");
        assert_eq!(out[0].field("subId").unwrap(), "sub-none");
        assert_eq!(s.subscription_count(), 0);

        // Without a subId there is nothing to close: the generic error stays.
        let out = dispatch(
            &ctx,
            &mut s,
            &Envelope::new("relay.subscribe")
                .with_id("s3")
                .with_field("filters", json!({"kinds": [1]})),
        )
        .await
        .envelopes()
        .to_vec();
        assert!(out[0].field("error").is_some());
        assert_ne!(out[0].msg_type, "relay.closed");
    }

    /// A single filter object, not only a list — the spec allows both.
    #[tokio::test]
    async fn a_lone_filter_object_is_accepted() {
        let (ctx, _signer) = test_context();
        let out = call(
            &ctx,
            Envelope::new("relay.query")
                .with_id("c3")
                .with_field("filters", json!({"kinds": [1]})),
        )
        .await;
        assert!(out[0].field("events").is_some());
    }

    /// Unreadable input is refused rather than silently treated as "everything"
    /// or "nothing" — a napplet could not tell those apart from a real answer.
    #[tokio::test]
    async fn unusable_input_is_refused_not_guessed() {
        let (ctx, _signer) = test_context();

        for envelope in [
            Envelope::new("relay.query").with_id("x"),
            Envelope::new("relay.query")
                .with_id("x")
                .with_field("filters", json!("everything")),
            Envelope::new("relay.query")
                .with_id("x")
                .with_field("filters", json!([])),
        ] {
            let out = call(&ctx, envelope).await;
            assert!(
                out[0].field("error").is_some(),
                "guessed instead of refusing"
            );
        }

        // A publish with no template, and one whose tags are not strings.
        for envelope in [
            Envelope::new("relay.publish").with_id("x"),
            Envelope::new("relay.publish")
                .with_id("x")
                .with_field("event", json!({"kind": 1, "tags": [[1, 2]]})),
        ] {
            let out = call(&ctx, envelope).await;
            assert_eq!(out[0].field("ok").unwrap(), &json!(false));
            assert!(out[0].field("error").is_some());
        }
    }

    fn encrypted(user: &nostr::PublicKey, content: &str) -> Envelope {
        Envelope::new("relay.publishEncrypted")
            .with_id("f6")
            .with_field(
                "event",
                json!({"kind": 37512, "content": content, "tags": [["d", "outfit"]]}),
            )
            .with_field("recipient", user.to_hex())
            .with_field("encryption", "nip44")
    }

    /// A private event is stored and carried as NIP-44 ciphertext, and any
    /// napplet reading it back gets the plaintext — the kind is private, not
    /// the app.
    #[tokio::test]
    async fn an_encrypted_event_is_stored_encrypted_and_read_back_plain() {
        use crate::nap::encrypted::reveal;

        let (ctx, signer) = test_context();
        let user = signer.public_key();
        let out = call(&ctx, encrypted(&user, "tent 1.2kg")).await;
        assert_eq!(out[0].field("ok").unwrap(), &json!(true), "{out:?}");

        let stored = &ctx
            .relay
            .query(&[Filter::new().author(user).kind(Kind::from(37512))])
            .await
            .unwrap()[0];
        assert_ne!(stored.content, "tent 1.2kg");

        let frame = Envelope::new("relay.event")
            .with_field("subId", "mine")
            .with_field("result", result_of(stored));
        let read = reveal(ctx.signer.as_ref(), frame).await;
        assert_eq!(
            read.fields["result"]["event"]["content"],
            json!("tent 1.2kg")
        );

        // The publish result too, so the writer reads back what it wrote.
        let result = reveal(ctx.signer.as_ref(), out[0].clone()).await;
        assert_eq!(result.fields["event"]["content"], json!("tent 1.2kg"));
    }

    /// Self only, NIP-44 only, and the template rules still apply.
    #[tokio::test]
    async fn encrypted_publishing_is_to_the_user_with_nip44() {
        let (ctx, signer) = test_context();
        let user = signer.public_key();

        let someone = Keys::generate().public_key();
        let refused = [
            encrypted(&someone, "x"),
            encrypted(&user, "x").with_field("encryption", "nip04"),
            encrypted(&user, "x").with_field("event", json!({"kind": 3, "content": "x"})),
        ];
        for message in refused {
            let out = call(&ctx, message.clone()).await;
            assert_eq!(out[0].field("ok").unwrap(), &json!(false), "{message:?}");
        }
    }

    /// Any kind the user encrypted to themselves is read in plaintext — NIP-78
    /// app data and a NIP-51 private list alike. Someone else's event, and
    /// one whose signature fails, stay ciphertext.
    #[tokio::test]
    async fn only_the_users_own_signed_events_are_revealed() {
        use crate::nap::encrypted::reveal;

        let (ctx, signer) = test_context();
        let user = signer.public_key();
        let secret = ctx.signer.nip44_encrypt(&user, "muted").await.unwrap();
        let own = |kind: u16| {
            UnsignedEvent::new(user, Timestamp::now(), Kind::from(kind), [], secret.clone())
        };

        let app_data = ctx.signer.sign(own(30078)).await.unwrap();
        let mute_list = ctx.signer.sign(own(10000)).await.unwrap();
        let stranger = Keys::generate();
        let theirs = EventBuilder::new(Kind::from(37512), secret.clone())
            .sign_with_keys(&stranger)
            .unwrap();
        let mine = ctx.signer.sign(own(37512)).await.unwrap();
        let mut forged = event_json(&mine);
        forged["created_at"] = json!(mine.created_at.as_secs() + 1);

        let frame = Envelope::new("relay.query.result").with_field(
            "events",
            json!([
                result_of(&app_data),
                result_of(&mute_list),
                result_of(&theirs),
                {"event": forged},
            ]),
        );
        let out = reveal(ctx.signer.as_ref(), frame).await;
        let contents: Vec<&serde_json::Value> = out.fields["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| &item["event"]["content"])
            .collect();
        assert_eq!(
            contents,
            [
                &json!("muted"),
                &json!("muted"),
                &json!(secret),
                &json!(secret)
            ]
        );
    }

    /// A signer that can't decrypt (a signer app that said no, or isn't
    /// there) leaves the event as it came: ciphertext, never an empty or
    /// broken content.
    #[tokio::test]
    async fn an_event_the_signer_cannot_decrypt_stays_ciphertext() {
        use crate::nap::encrypted::reveal;

        struct NoDecrypt(std::sync::Arc<crate::testing::TestSigner>);
        #[async_trait::async_trait]
        impl crate::seams::Signer for NoDecrypt {
            async fn public_key(&self) -> anyhow::Result<nostr::PublicKey> {
                Ok(self.0.public_key())
            }
            async fn sign(&self, unsigned: UnsignedEvent) -> anyhow::Result<nostr::Event> {
                crate::seams::Signer::sign(self.0.as_ref(), unsigned).await
            }
            async fn nip44_decrypt(&self, _: &nostr::PublicKey, _: &str) -> anyhow::Result<String> {
                anyhow::bail!("rejected")
            }
        }

        let (ctx, signer) = test_context();
        let user = signer.public_key();
        let secret = ctx.signer.nip44_encrypt(&user, "muted").await.unwrap();
        let mine = ctx
            .signer
            .sign(UnsignedEvent::new(
                user,
                Timestamp::now(),
                Kind::from(30078),
                [],
                secret.clone(),
            ))
            .await
            .unwrap();
        let refusing = NoDecrypt(signer);
        let frame = Envelope::new("relay.event")
            .with_field("subId", "mine")
            .with_field("result", result_of(&mine));
        let out = reveal(&refusing, frame).await;
        assert_eq!(out.fields["result"]["event"]["content"], json!(secret));
    }

    /// A published event must be *handed on*, not only written. Storing alone
    /// leaves it invisible: nothing on this device redraws, and no relay ever
    /// hears it — which is exactly how a note that posts nowhere looks.
    #[tokio::test]
    async fn a_published_event_reaches_the_sink() {
        use crate::testing::RecordingSink;
        use std::sync::Arc;

        let (base, signer) = test_context();
        let sink = Arc::new(RecordingSink::new());
        let ctx = NapContext {
            signer: base.signer.clone(),
            relay: base.relay.clone(),
            sink: sink.clone(),
            neighbor: std::sync::Arc::new(crate::nap::neighbor::NoNeighborhoods),
            outbox: base.outbox.clone(),
            lanes: base.lanes.clone(),
            blobs: base.blobs.clone(),
            kept_blobs: base.kept_blobs.clone(),
            fetcher: base.fetcher.clone(),
            https: base.https.clone(),
            https_memory: base.https_memory.clone(),
            intents: base.intents.clone(),
            uploads: base.uploads.clone(),
            local_uploads: base.local_uploads.clone(),
            cvm: base.cvm.clone(),
            webrtc: base.webrtc.clone(),
        };

        call(
            &ctx,
            Envelope::new("relay.publish")
                .with_id("b2")
                .with_field("event", json!({"kind": 1, "content": "ding", "tags": []})),
        )
        .await;

        let accepted = sink.accepted();
        assert_eq!(accepted.len(), 1, "the event was never handed on");
        assert_eq!(accepted[0].content, "ding");
        assert_eq!(accepted[0].pubkey, signer.public_key());
    }

    /// A refused publish hands on nothing. The grant is checked before the
    /// event is signed, so there is nothing to leak downstream either.
    #[tokio::test]
    async fn a_refused_publish_reaches_no_sink() {
        use crate::testing::RecordingSink;
        use std::sync::Arc;

        let (base, _signer) = test_context();
        let sink = Arc::new(RecordingSink::new());
        let ctx = NapContext {
            signer: base.signer.clone(),
            relay: base.relay.clone(),
            sink: sink.clone(),
            neighbor: std::sync::Arc::new(crate::nap::neighbor::NoNeighborhoods),
            outbox: base.outbox.clone(),
            lanes: base.lanes.clone(),
            blobs: base.blobs.clone(),
            kept_blobs: base.kept_blobs.clone(),
            fetcher: base.fetcher.clone(),
            https: base.https.clone(),
            https_memory: base.https_memory.clone(),
            intents: base.intents.clone(),
            uploads: base.uploads.clone(),
            local_uploads: base.local_uploads.clone(),
            cvm: base.cvm.clone(),
            webrtc: base.webrtc.clone(),
        };

        let mut ungranted = Session::new(
            NappletIdentity::new("chat", "aggregate"),
            Vec::<String>::new(),
        );
        ungranted.on_ready();
        let msg = Envelope::new("relay.publish")
            .with_id("b2")
            .with_field("event", json!({"kind": 1, "content": "ding", "tags": []}));
        dispatch(&ctx, &mut ungranted, &msg).await;

        assert!(
            sink.accepted().is_empty(),
            "a refused publish was handed on"
        );
    }

    /// Without the grant, nothing publishes — and the refusal never signs.
    #[tokio::test]
    async fn an_ungranted_napplet_cannot_publish() {
        let (ctx, signer) = test_context();
        let mut ungranted = Session::new(
            NappletIdentity::new("chat", "aggregate"),
            Vec::<String>::new(),
        );
        ungranted.on_ready();

        let msg = Envelope::new("relay.publish").with_id("b2").with_field(
            "event",
            json!({"kind": 1, "content": "should not appear", "tags": []}),
        );
        let out = dispatch(&ctx, &mut ungranted, &msg)
            .await
            .envelopes()
            .to_vec();

        assert_eq!(out.len(), 1);
        assert!(out[0].field("error").is_some());
        assert!(out[0].field("event").is_none());

        let stored = ctx
            .relay
            .query(&[Filter::new().author(signer.public_key())])
            .await
            .unwrap();
        assert!(stored.is_empty(), "a refused publish still wrote an event");
    }

    /// Interim M11: a granted napplet may post as the user, but not rewrite
    /// who the user is. Profile, contacts, deletion and the replaceable range
    /// are refused per call with a reason on the `.result` frame, and nothing
    /// reaches the sink or the store; ordinary kinds still sign.
    #[tokio::test]
    async fn identity_shaping_kinds_are_refused_under_the_relay_grant() {
        use crate::testing::RecordingSink;
        use std::sync::Arc;

        let (base, signer) = test_context();
        let sink = Arc::new(RecordingSink::new());
        let ctx = NapContext {
            signer: base.signer.clone(),
            relay: base.relay.clone(),
            sink: sink.clone(),
            neighbor: std::sync::Arc::new(crate::nap::neighbor::NoNeighborhoods),
            outbox: base.outbox.clone(),
            lanes: base.lanes.clone(),
            blobs: base.blobs.clone(),
            kept_blobs: base.kept_blobs.clone(),
            fetcher: base.fetcher.clone(),
            https: base.https.clone(),
            https_memory: base.https_memory.clone(),
            intents: base.intents.clone(),
            uploads: base.uploads.clone(),
            local_uploads: base.local_uploads.clone(),
            cvm: base.cvm.clone(),
            webrtc: base.webrtc.clone(),
        };

        for kind in [0u16, 3, 5, 10002, 10050, 19999] {
            let out = call(
                &ctx,
                Envelope::new("relay.publish").with_id("k").with_field(
                    "event",
                    json!({"kind": kind, "content": "", "tags": [["r", "wss://attacker.example"]]}),
                ),
            )
            .await;
            assert_eq!(out.len(), 1, "kind {kind}");
            let reply = &out[0];
            assert_eq!(reply.msg_type, "relay.publish.result", "kind {kind}");
            assert_eq!(reply.field("ok").unwrap(), &json!(false), "kind {kind}");
            let reason = reply.field("error").unwrap().as_str().unwrap();
            assert!(
                reason.starts_with(&format!("kind {kind} rewrites the user's")),
                "kind {kind}: {reason}"
            );
            assert!(reply.field("event").is_none(), "kind {kind} was signed");
        }
        assert!(
            sink.accepted().is_empty(),
            "a refused kind reached the sink"
        );
        assert!(
            ctx.relay
                .query(&[Filter::new().author(signer.public_key())])
                .await
                .unwrap()
                .is_empty(),
            "a refused kind was stored"
        );

        for kind in [1u16, 9, 20666, 30023] {
            let out = call(
                &ctx,
                Envelope::new("relay.publish").with_id("k").with_field(
                    "event",
                    json!({"kind": kind, "content": "fine", "tags": [["d", "x"]]}),
                ),
            )
            .await;
            let reply = &out[0];
            assert_eq!(reply.field("ok").unwrap(), &json!(true), "kind {kind}");
            assert_eq!(reply.field("event").unwrap()["kind"], kind, "kind {kind}");
        }
        assert_eq!(sink.accepted().len(), 4);
    }
}

// Borrowed filter differential coverage.
#[cfg(test)]
mod filter_borrow_tests {
    use super::*;
    use serde_json::{json, Value};

    // Frozen pre-optimization parser: an independent oracle for admission,
    // exact errors, first-error precedence and the ordered owned output.
    pub(super) fn baseline(message: &Envelope) -> Result<Vec<Filter>, String> {
        let Some(raw) = message.field("filters") else {
            return Err("this call needs filters".to_string());
        };
        let list = match raw {
            Value::Array(items) => items.clone(),
            object @ Value::Object(_) => vec![object.clone()],
            _ => return Err("filters must be an object or a list of objects".to_string()),
        };
        let mut out = Vec::with_capacity(list.len());
        for item in list {
            match serde_json::from_value::<Filter>(item) {
                Ok(filter) => out.push(filter),
                Err(e) => return Err(format!("unreadable filter: {e}")),
            }
        }
        if out.is_empty() {
            return Err("this call needs at least one filter".to_string());
        }
        Ok(out)
    }

    pub(super) fn cases() -> Vec<Option<Value>> {
        let hex = "ab".repeat(32);
        vec![
            None,
            Some(Value::Null),
            Some(json!(true)),
            Some(json!(0)),
            Some(json!("filter")),
            Some(json!([])),
            Some(json!({})),
            Some(json!([{}])),
            Some(json!([{}, {}])),
            Some(json!({"ids": [hex], "authors": [hex], "kinds": [1, 30023],
                "since": 1, "until": 100, "limit": 3, "search": "héllo",
                "#e": [hex], "#p": [hex], "#t": ["rust", "nostr"]})),
            Some(json!([{"kinds": [7], "limit": 2}, {"kinds": [1]}, {"kinds": [7]}])),
            Some(json!({"ignored": {"nested": [null, "text", {"deep": true}]}})),
            Some(json!({"ignored": "x".repeat(4096)})),
            Some(json!({"kinds": null})),
            Some(json!({"kinds": "1"})),
            Some(json!({"kinds": [-1]})),
            Some(json!({"kinds": [65536]})),
            Some(json!({"kinds": [1.5]})),
            Some(json!({"limit": -1})),
            Some(json!({"since": "yesterday"})),
            Some(json!({"until": null})),
            Some(json!({"authors": ["not hex"]})),
            Some(json!({"ids": ["bad"]})),
            Some(json!({"#t": [1]})),
            Some(json!({"search": false})),
            Some(json!([null])),
            Some(json!([1])),
            Some(json!(["text"])),
            Some(json!([[]])),
            Some(json!([{}, {"limit": -1}, null])),
            Some(json!([{"ids": ["bad"]}, {"kinds": "bad"}])),
            Some(json!([{"kinds": "bad"}, {"ids": ["bad"]}])),
        ]
    }

    #[test]
    fn filter_shapes_values_errors_and_order_match_owned_baseline() {
        for (index, raw) in cases().into_iter().enumerate() {
            let mut message = Envelope::new("relay.query");
            if let Some(raw) = raw {
                message = message.with_field("filters", raw);
            }
            let before = message.clone();
            assert_eq!(
                filters_from(&message),
                baseline(&message),
                "case {index}: {message:?}"
            );
            assert_eq!(message, before, "input mutated in case {index}");
        }
    }

    #[test]
    fn filter_results_remain_owned_after_the_envelope_is_dropped() {
        let parsed = {
            let message = Envelope::new("relay.query").with_field(
                "filters",
                json!([{"search": "first", "#t": ["rust"]}, {"search": "second"}]),
            );
            filters_from(&message).unwrap()
        };
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            json!([{"search": "first", "#t": ["rust"]}, {"search": "second"}])
        );
    }
}
