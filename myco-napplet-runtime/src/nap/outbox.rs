//! NAP-OUTBOX — outbox-aware relay access.
//!
//! A napplet can already reach relays through NAP-RELAY; then every napplet
//! has to discover NIP-65 lists, pick an author's write relays, fall back when
//! a list is missing and deduplicate what comes back. NAP-OUTBOX moves that
//! into the shell: the napplet hands over filters and intent, the shell
//! resolves the relays, asks them, deduplicates by id and says how sure it is.
//!
//! ## The two lanes
//!
//! A plan is a list of [`RelayLane`]s — this device's relay, or an internet
//! relay. A `.fips` URL (a peer's relay over the mesh) is refused: what people
//! nearby share travels through NAP-NEIGHBOR, and nothing in this domain
//! reaches a peer.
//!
//! ## What is awaited and what is not
//!
//! `getEvent`, `query` and `publish` wait for their lanes, bounded — a napplet
//! asked for relay-selected results and gets them, with `incomplete` when a
//! lane never answered. The reads answer early: their wire has one result
//! frame, so rather than wait out the slowest relay they answer a short
//! grace after the first remote lane returns events, or at a cap when only
//! this device has (see [`crate::nap::QUERY_EARLY`]). `getEvent` answers from
//! the first lane with the id, this device included: an event never
//! changes. Lanes left out keep going, and what they find is kept here.
//!
//! `subscribe` waits for nothing: it answers the local backlog, then plans
//! and pulls the remote lanes *into* the local relay behind the answer. Each
//! lane's events land as that lane answers and are delivered as
//! `outbox.event` the same way a live event is. The spec has no
//! `outbox.eose` for exactly this reason.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use nostr::{Event, EventId, Filter, PublicKey};

use crate::dispatch::NapContext;
use crate::nap::relay::{event_json, filters_from, signed_or_template};
use crate::seams::{Direction, Envelope, RelayLane, RelayPlan};
use crate::session::Session;

/// How long a read waits for its lanes when the napplet did not say.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a publish waits for its lanes. Not a napplet option in the spec.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(8);

/// How many relays beyond this device must take a publish before the
/// napplet is told it succeeded. The rest keep going in the background: one
/// slow relay out of five used to hold every "Published" for the full
/// timeout. Two, not one, so a success means the event is findable from more
/// than a single server.
const PUBLISH_QUORUM: usize = 2;
/// How long the answer waits for the `toInboxes` relays. NAP-OUTBOX makes
/// each a required target whose failure must be reported, so the answer
/// waits for every one of them — but only this long: one that has not
/// answered by then is reported as not accepted, and delivery to it carries
/// on behind the answer. A publish naming a dozen people's inboxes used to
/// hold "Published" for the full [`PUBLISH_TIMEOUT`] on the slowest of them,
/// and for every one of the user's own outbox relays too.
const INBOX_WAIT: Duration = Duration::from_secs(3);
/// Bounds on a napplet-supplied `timeoutMs`: below the floor a distant relay
/// cannot answer, above the ceiling the session loop is hostage.
const MIN_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_TIMEOUT: Duration = Duration::from_secs(30);

/// Handle an inbound `outbox.*` message.
pub async fn handle(ctx: &NapContext, session: &mut Session, message: &Envelope) -> Vec<Envelope> {
    match message.action() {
        "getEvent" => vec![get_event(ctx, session, message).await],
        "query" => vec![query(ctx, session, message).await],
        "subscribe" => subscribe(ctx, session, message).await,
        "close" => {
            let Some(sub_id) = message.field("subId").and_then(|v| v.as_str()) else {
                return Vec::new();
            };
            session.unsubscribe_in("outbox", sub_id);
            // A lifecycle message answers the request, as the spec asks; the
            // napplet's shim has already forgotten the id and ignores it.
            vec![Envelope::new("outbox.closed")
                .with_field("subId", sub_id)
                .with_field("reason", "closed")]
        }
        "publish" => vec![publish(ctx, session, message).await],
        "resolveRelays" => vec![resolve_relays(ctx, message).await],
        _ => Vec::new(),
    }
}

/// `outbox.getEvent` — one event by id, from the author's relays when an
/// author is hinted, from policy relays otherwise.
async fn get_event(ctx: &NapContext, session: &Session, message: &Envelope) -> Envelope {
    let id = match message.field("eventId").and_then(|v| v.as_str()) {
        Some(hex) => match EventId::from_hex(hex) {
            Ok(id) => id,
            Err(_) => return message.to_error("invalid event id"),
        },
        None => return message.to_error("getEvent needs an eventId"),
    };
    let options = options_of(message);
    let authors = match pubkeys_in(options, "author") {
        Ok(authors) => authors,
        Err(e) => return message.to_error(e),
    };
    let (hints, addresses) = match hint_lanes(options) {
        Ok(hints) => hints,
        Err(e) => return message.to_error(e),
    };
    let timeout = timeout_in(options, DEFAULT_READ_TIMEOUT);
    // Named neighborhoods are read through the host, never as lanes.
    let from_addresses = if addresses.is_empty() {
        Vec::new()
    } else {
        match crate::nap::neighbor::route::read(ctx, session, &addresses, &[Filter::new().id(id)])
            .await
        {
            Ok(events) => events,
            Err(e) => return message.to_error(e.as_str()),
        }
    };

    let plan = ctx
        .outbox
        .plan_stored(Direction::Read, &authors, &hints)
        .await;
    let lanes = dedupe(
        std::iter::once(RelayLane::Local)
            .chain(plan.lanes.iter().cloned())
            .chain(hints),
    );
    // One id is one event, and an event never changes: the first lane to
    // have it — this device's included — is the answer.
    let mut answers = ctx
        .lanes
        .query_early(
            &lanes,
            &[Filter::new().id(id)],
            timeout,
            crate::seams::EarlyAnswer {
                grace: Duration::ZERO,
                local_cap: Duration::ZERO,
            },
            &session.work(),
        )
        .await;
    answers.push((RelayLane::Local, Some(from_addresses)));

    let mut found: Option<Event> = None;
    let mut hints_for: Vec<String> = Vec::new();
    let mut incomplete = !plan.missing_authors.is_empty();
    for (lane, events) in answers {
        let Some(events) = events else {
            incomplete = true;
            continue;
        };
        // The shell MUST check the id matches what was asked for.
        if let Some(event) = events.into_iter().find(|e| e.id == id) {
            if let Some(url) = lane.url() {
                hints_for.push(url.to_string());
            }
            found.get_or_insert(event);
        }
    }

    let mut out = message.to_result();
    match found {
        Some(event) => {
            out = out.with_field("result", result_with_hints(&event, &hints_for));
        }
        None => {
            out = out.with_field("error", "not found");
        }
    }
    if incomplete {
        out = out.with_field("incomplete", true);
    }
    out
}

/// `outbox.query` — a one-shot, relay-selected query, deduplicated by id.
///
/// Answered early (see [`crate::nap::QUERY_EARLY`]): lanes not heard from by
/// then make the answer `incomplete`, as an unreachable one does. Only the
/// newest of each replaceable is returned, whichever lane had it.
async fn query(ctx: &NapContext, session: &Session, message: &Envelope) -> Envelope {
    let filters = match filters_from(message) {
        Ok(filters) => filters,
        Err(e) => return message.to_error(e),
    };
    let options = options_of(message);
    let mut authors = match pubkeys_in(options, "authors") {
        Ok(authors) => authors,
        Err(e) => return message.to_error(e),
    };
    for filter in &filters {
        if let Some(set) = &filter.authors {
            authors.extend(set.iter().copied());
        }
    }
    let authors = dedupe_keys(authors);
    let (hints, addresses) = match hint_lanes(options) {
        Ok(hints) => hints,
        Err(e) => return message.to_error(e),
    };
    let timeout = timeout_in(options, DEFAULT_READ_TIMEOUT);
    let limit = options
        .and_then(|o| o.get("limit"))
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    // Named neighborhoods are read through the host, never as lanes.
    let from_addresses = if addresses.is_empty() {
        Vec::new()
    } else {
        match crate::nap::neighbor::route::read(ctx, session, &addresses, &filters).await {
            Ok(events) => events,
            Err(e) => return message.to_error(e.as_str()),
        }
    };

    let plan = ctx
        .outbox
        .plan_stored(Direction::Read, &authors, &hints)
        .await;
    let lanes = dedupe(
        std::iter::once(RelayLane::Local)
            .chain(plan.lanes.iter().cloned())
            .chain(hints),
    );
    let mut answers = ctx
        .lanes
        .query_early(
            &lanes,
            &filters,
            timeout,
            crate::nap::QUERY_EARLY,
            &session.work(),
        )
        .await;
    answers.push((RelayLane::Local, Some(from_addresses)));

    let mut incomplete = !plan.missing_authors.is_empty();
    let (events, hints_by_id) = merge(answers, &mut incomplete);
    let events: Vec<serde_json::Value> = events
        .into_iter()
        .take(limit.unwrap_or(usize::MAX))
        .map(|e| {
            let hints = hints_by_id.get(&e.id).cloned().unwrap_or_default();
            result_with_hints(&e, &hints)
        })
        .collect();

    let mut out = message.to_result().with_field("events", events);
    if incomplete {
        out = out.with_field("incomplete", true);
    }
    out
}

/// `outbox.subscribe` — register the filters, answer the local backlog, and
/// pull the planned lanes into the local relay for live delivery.
///
/// The plan is made behind the answer, not before it: resolving an author
/// nobody has a relay list for waits on the network, and this call holds the
/// napplet's session. What this device holds goes out first, always.
async fn subscribe(ctx: &NapContext, session: &mut Session, message: &Envelope) -> Vec<Envelope> {
    let sub_id = match message.field("subId").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => return vec![message.to_error("subscribe needs a subId")],
    };
    let closed = |reason: String| {
        vec![Envelope::new("outbox.closed")
            .with_field("subId", sub_id.clone())
            .with_field("reason", reason)]
    };
    let filters = match filters_from(message) {
        Ok(filters) => filters,
        Err(e) => return closed(e),
    };
    let options = options_of(message);
    let mut authors = match pubkeys_in(options, "authors") {
        Ok(authors) => authors,
        Err(e) => return closed(e),
    };
    for filter in &filters {
        if let Some(set) = &filter.authors {
            authors.extend(set.iter().copied());
        }
    }
    let authors = dedupe_keys(authors);
    let (hints, addresses) = match hint_lanes(options) {
        Ok(hints) => hints,
        Err(e) => return closed(e),
    };
    if !addresses.is_empty() && !session.is_granted("neighbor") {
        return closed(super::neighbor::NeighborError::Denied.as_str().to_string());
    }

    let mut out =
        match crate::nap::open_subscription(ctx, session, "outbox", &sub_id, &filters, Vec::new())
            .await
        {
            Ok(backlog) => backlog,
            Err(reason) => return closed(reason),
        };
    // Named neighborhoods followed through the host, as `relay.subscribe`
    // on each address is.
    if !addresses.is_empty() {
        match crate::nap::neighbor::route::follow(
            ctx, session, "outbox", &sub_id, &filters, &addresses,
        )
        .await
        {
            Ok(frames) => out.extend(frames),
            Err(e) => {
                session.unsubscribe_in("outbox", &sub_id);
                return closed(e.as_str().to_string());
            }
        }
    }

    if let Err(e) = ctx
        .lanes
        .pull_plan_into_local(
            ctx.outbox.clone(),
            authors,
            hints,
            filters,
            &session.sub_work("outbox", &sub_id),
        )
        .await
    {
        tracing::warn!(sub_id, error = %e, "outbox pull could not be started");
    }
    out
}

/// `outbox.publish` — sign once, fan out to the user's outbox, the named
/// inboxes and any validated explicit relays, and say per relay how it went.
/// An event the napplet was delivered goes out as it is (NAP-LOCAL); the
/// local lane keeps it, unless it was published into a neighborhood address.
async fn publish(
    ctx: &NapContext,
    session: &crate::session::Session,
    message: &Envelope,
) -> Envelope {
    let options = options_of(message);
    let (explicit, addresses) = match hint_lanes_and_addresses(options) {
        Ok(hints) => hints,
        Err(e) => return failed(message, e),
    };
    let to_outbox = options
        .and_then(|o| o.get("toOutbox"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let inboxes = match pubkeys_in(options, "toInboxes") {
        Ok(keys) => dedupe_keys(keys),
        Err(e) => return failed(message, e),
    };

    // Plans first, template second: a fanout that cannot be satisfied is
    // reported before anything is signed, so a refused publish leaves no
    // event behind.
    // NAP-NEIGHBOR: traffic to a neighborhood address goes only to its
    // peers, never to this device's relay as a side effect; there every
    // napplet's device-wide subscription would see it. What the napplet
    // asks for besides (`toOutbox`, inboxes, relay URLs) still goes out.
    let keep_here = addresses.is_empty();
    let mut lanes: Vec<RelayLane> = if keep_here {
        vec![RelayLane::Local]
    } else {
        Vec::new()
    };
    if to_outbox {
        let Ok(user) = ctx.signer.public_key().await else {
            return failed(message, "there is no user key on this device yet");
        };
        // The user's own outbox is where their events are read from: every
        // write relay they list, not the two a read would settle for.
        lanes.extend(ctx.outbox.plan(Direction::Publish, &[user]).await.lanes);
    }
    // The recipients' inbox relays: required targets, each reported.
    let mut required: Vec<RelayLane> = Vec::new();
    if !inboxes.is_empty() {
        let plan = ctx.outbox.plan(Direction::Write, &inboxes).await;
        if !plan.missing_authors.is_empty() {
            return failed(message, "relay list unavailable");
        }
        required.extend(plan.lanes.iter().filter(|l| l.url().is_some()).cloned());
        lanes.extend(plan.lanes);
    }
    lanes.extend(explicit);
    let lanes = dedupe(lanes);

    let signed = match signed_or_template(ctx, session, message, true).await {
        Ok((event, _)) => event,
        Err(e) => return failed(message, e),
    };

    let (stored, mut relays) = if lanes.is_empty() {
        (false, serde_json::Map::new())
    } else {
        publish_to_quorum(ctx, lanes, &signed, &required).await
    };
    if keep_here && !stored {
        return failed(message, "could not store the event");
    }
    // NAP-NEIGHBOR: each address is reported like a relay, under the address
    // the napplet named.
    let mut refused = None;
    let mut any_address = false;
    for (addr, r) in crate::nap::neighbor::route::publish(ctx, session, &addresses, &signed).await {
        match &r {
            Ok(_) => any_address = true,
            Err(e) => {
                tracing::info!(error = %e, "neighborhood publish refused");
                refused.get_or_insert_with(|| e.as_str().to_string());
            }
        }
        relays.insert(addr, serde_json::Value::Bool(r.is_ok()));
    }
    // Only addresses, and none took it: nothing holds the event.
    if !keep_here && !any_address && !relays.values().any(|v| v.as_bool() == Some(true)) {
        return failed(
            message,
            refused.unwrap_or_else(|| "could not store the event".to_string()),
        )
        .with_field("relays", serde_json::Value::Object(relays));
    }

    let id = signed.id.to_hex();
    tracing::info!(kind = %signed.kind.as_u16(), event = %id, relays = relays.len(), "napplet published via outbox");
    message
        .to_result()
        .with_field("ok", true)
        .with_field("event", event_json(&signed))
        .with_field("eventId", id)
        .with_field("relays", serde_json::Value::Object(relays))
}

/// Publish through the lane seam's quorum: the answer comes once the event is
/// stored here and `quorum` other relays have taken it (or all have
/// answered). Lanes still going are absent from the returned map — a
/// napplet reads `relays` as what is known, not as the whole plan.
async fn publish_to_quorum(
    ctx: &NapContext,
    lanes: Vec<RelayLane>,
    event: &Event,
    required: &[RelayLane],
) -> (bool, serde_json::Map<String, serde_json::Value>) {
    let outcomes = ctx
        .lanes
        .publish_quorum(
            &lanes,
            event,
            PUBLISH_TIMEOUT,
            PUBLISH_QUORUM,
            required,
            INBOX_WAIT,
        )
        .await;
    let mut relays = serde_json::Map::new();
    let mut stored = false;
    for (lane, ok) in outcomes {
        match lane.url() {
            None => stored = ok,
            Some(url) => {
                relays.insert(url.to_string(), serde_json::Value::Bool(ok));
            }
        }
    }
    (stored, relays)
}

/// `outbox.resolveRelays` — the plan the shell would use, for diagnostics.
async fn resolve_relays(ctx: &NapContext, message: &Envelope) -> Envelope {
    let target = message.field("target").and_then(|v| v.as_object());
    let mut authors = match pubkeys_in(target, "authors") {
        Ok(keys) => keys,
        Err(e) => return message.to_error(e),
    };
    match pubkeys_in(target, "pubkey") {
        Ok(keys) => authors.extend(keys),
        Err(e) => return message.to_error(e),
    }
    let authors = dedupe_keys(authors);
    let direction = match target
        .and_then(|t| t.get("direction"))
        .and_then(|v| v.as_str())
        .unwrap_or("read")
    {
        "read" => Direction::Read,
        "write" => Direction::Write,
        _ => return message.to_error("direction must be read or write"),
    };

    let plan = ctx.outbox.plan(direction, &authors).await;
    message.to_result().with_field("plan", plan_json(&plan))
}

/// The `outbox.event` frames a session should receive for an arriving event.
pub fn deliveries_for(session: &Session, event: &Event) -> Vec<Envelope> {
    crate::nap::deliveries_in(session, "outbox", event)
}

// --- helpers ---------------------------------------------------------------

fn options_of(message: &Envelope) -> Option<&serde_json::Map<String, serde_json::Value>> {
    message.field("options").and_then(|v| v.as_object())
}

/// Public keys under `key` in `object`: a hex string, or a list of them.
/// Absent is empty; present and unreadable is an error, because an author a
/// napplet named and the shell silently dropped would route its query to the
/// wrong relays with no way to tell.
fn pubkeys_in(
    object: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Result<Vec<PublicKey>, String> {
    let Some(value) = object.and_then(|o| o.get(key)) else {
        return Ok(Vec::new());
    };
    let items: Vec<&serde_json::Value> = match value {
        serde_json::Value::Null => return Ok(Vec::new()),
        serde_json::Value::Array(items) => items.iter().collect(),
        single => vec![single],
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(hex) = item.as_str() else {
            return Err(format!("{key} must be hex public keys"));
        };
        match PublicKey::from_hex(hex) {
            Ok(pk) => out.push(pk),
            Err(_) => return Err(format!("{key}: invalid public key")),
        }
    }
    Ok(out)
}

fn dedupe_keys(keys: Vec<PublicKey>) -> Vec<PublicKey> {
    let mut seen = BTreeSet::new();
    keys.into_iter().filter(|k| seen.insert(*k)).collect()
}

fn dedupe(lanes: impl IntoIterator<Item = RelayLane>) -> Vec<RelayLane> {
    let mut seen = std::collections::HashSet::new();
    lanes
        .into_iter()
        .filter(|l| seen.insert(crate::seams::lane_key(l)))
        .collect()
}

/// The most relays a napplet may name in one call. Every lane is dialled at
/// once and held for up to `MAX_TIMEOUT`; NIP-65 practice is a handful, and
/// ten is already more than any real list.
pub const MAX_HINT_RELAYS: usize = 10;

/// `options.relays` for a read: relay lanes, and `neighborhood:` addresses,
/// which are read through the host as `relay.subscribe` on the address is
/// ([`crate::nap::neighbor::route::read`]). NAP-NEIGHBOR accepts them here.
fn hint_lanes(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<(Vec<RelayLane>, Vec<String>), String> {
    hint_lanes_and_addresses(options)
}

/// `options.relays`, validated, with `neighborhood:` addresses set apart for
/// the host. A napplet may name relays; it may not make the shell connect to
/// a loopback or private-network address, and it may not name so many that
/// one call opens thousands of sockets. Addresses count toward that cap.
fn hint_lanes_and_addresses(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<(Vec<RelayLane>, Vec<String>), String> {
    let Some(raw) = options.and_then(|o| o.get("relays")) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let Some(items) = raw.as_array() else {
        return Err("relays must be a list of URLs".to_string());
    };
    if items.len() > MAX_HINT_RELAYS {
        return Err(format!("at most {MAX_HINT_RELAYS} relays may be named"));
    }
    let mut out = Vec::with_capacity(items.len());
    let mut addresses = Vec::new();
    for item in items {
        let Some(url) = item.as_str() else {
            return Err("relays must be a list of URLs".to_string());
        };
        if crate::nap::neighbor::address::is_address(url) {
            if !addresses.iter().any(|a| a == url) {
                addresses.push(url.to_string());
            }
            continue;
        }
        out.push(validate_relay_url(url)?);
    }
    Ok((out, addresses))
}

/// Accept `ws://` and `wss://` URLs to public hosts; refuse anything that
/// would point the shell at itself, at a private network, or at a `.fips`
/// mesh peer.
///
/// Parsed by the `url` crate — the same parser the WebSocket client uses —
/// so the host *we* judge is the host *it* dials. Hand-splitting the
/// authority read `ws://x@127.0.0.1:4870` as host `x`; the client reads it
/// as userinfo on `127.0.0.1`, which is the ungated loopback relay. The
/// parser also normalises `127.1`, `2130706433`, `0x7f000001` and
/// `0177.0.0.1` to `127.0.0.1` before we look, so no shorthand slips past.
///
/// The lane keeps the URL as given. What a public *name* resolves to is checked again at the dial site, since
/// resolving is the dialler's, not this crate's.
pub fn validate_relay_url(url: &str) -> Result<RelayLane, String> {
    use nostr::types::url::Host;
    let parsed =
        nostr::Url::parse(url).map_err(|e| format!("relay URL is not a URL: {url} ({e})"))?;
    if !matches!(parsed.scheme(), "ws" | "wss") {
        return Err(format!("relay URL must be ws:// or wss://: {url}"));
    }
    // A `.fips` name is a peer's relay over the mesh, which no napplet
    // reaches through this domain. Refused before the userinfo check so the
    // reason names the mesh; `@` userinfo glued to a `.fips` label is
    // refused there too.
    if matches!(parsed.host(), Some(Host::Domain(d)) if d.trim_end_matches('.').ends_with(".fips"))
    {
        return Err(format!("mesh relay URLs are not supported: {url}"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("relay URL must not carry userinfo: {url}"));
    }
    let Some(host) = parsed.host() else {
        return Err(format!("relay URL has no host: {url}"));
    };
    match host {
        Host::Domain(domain) => {
            if is_private_name(domain) {
                return Err(format!("relay URL is not allowed: {url}"));
            }
        }
        Host::Ipv4(v4) => {
            if is_private_ip(std::net::IpAddr::V4(v4)) {
                return Err(format!("relay URL is not allowed: {url}"));
            }
        }
        Host::Ipv6(v6) => {
            if is_private_ip(std::net::IpAddr::V6(v6)) {
                return Err(format!("relay URL is not allowed: {url}"));
            }
        }
    }
    Ok(RelayLane::Internet {
        url: url.to_string(),
    })
}

/// A hostname that names this device or its LAN by convention rather than
/// by address: `localhost`, anything under it, and mDNS `.local`.
pub(crate) fn is_private_name(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local")
}

/// Whether an address is one a napplet must not make the shell dial: this
/// device, its LAN, or nowhere in particular.
///
/// v4: loopback, RFC 1918, link-local, unspecified, broadcast, multicast,
/// `0.0.0.0/8` and CGNAT (`100.64.0.0/10`, hand-rolled — `Ipv4Addr::is_shared`
/// is not stable). v6: loopback, unspecified, unique-local, link-local,
/// multicast, and a v4-mapped address is judged as its v4 —
/// `::ffff:192.168.1.2` is `192.168.1.2` to the socket. Not `to_ipv4()`, which
/// also maps `::1` to `0.0.0.1` and would misjudge the v6 loopback. A NAT64
/// address under the well-known prefix `64:ff9b::/96` is judged as the v4 it
/// carries; the local-use NAT64 prefix `64:ff9b:1::/48` is private.
///
/// Also the predicate the dial site applies to what a public name resolves to.
pub fn is_private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_ip(std::net::IpAddr::V4(v4));
            }
            let s = v6.segments();
            // NAT64's well-known prefix (RFC 6052) carries an IPv4 address in
            // its last 32 bits, and a network's NAT64 gateway forwards it
            // there — judged as that address. The local-use prefix
            // (RFC 8215) is the network's own: private.
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [a, b] = s[6].to_be_bytes();
                let [c, d] = s[7].to_be_bytes();
                return is_private_ip(std::net::IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)));
            }
            if s[..3] == [0x64, 0xff9b, 1] {
                return true;
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
        }
    }
}

fn timeout_in(
    options: Option<&serde_json::Map<String, serde_json::Value>>,
    default: Duration,
) -> Duration {
    options
        .and_then(|o| o.get("timeoutMs"))
        .and_then(|v| v.as_u64())
        .map(Duration::from_millis)
        .map(|d| d.clamp(MIN_TIMEOUT, MAX_TIMEOUT))
        .unwrap_or(default)
}

/// Merge per-lane answers: dedupe by id, newest first, remembering which
/// lanes returned each id for `relayHints`.
fn merge(
    answers: Vec<(RelayLane, Option<Vec<Event>>)>,
    incomplete: &mut bool,
) -> (Vec<Event>, HashMap<EventId, Vec<String>>) {
    let mut by_id: HashMap<EventId, Event> = HashMap::new();
    let mut hints: HashMap<EventId, Vec<String>> = HashMap::new();
    for (lane, events) in answers {
        let Some(events) = events else {
            *incomplete = true;
            continue;
        };
        for event in events {
            if let Some(url) = lane.url() {
                hints.entry(event.id).or_default().push(url.to_string());
            }
            by_id.entry(event.id).or_insert(event);
        }
    }
    (crate::nap::newest_per_slot(by_id.into_values()), hints)
}

/// A `RelayEventResult` with `sidecar.relayHints` when there is anything to
/// disclose. The local relay is never a hint: nothing outside this device
/// could use its address.
fn result_with_hints(event: &Event, hints: &[String]) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    out.insert("event".into(), event_json(event));
    if !hints.is_empty() {
        out.insert("sidecar".into(), serde_json::json!({ "relayHints": hints }));
    }
    serde_json::Value::Object(out)
}

fn plan_json(plan: &RelayPlan) -> serde_json::Value {
    let relays: Vec<&str> = plan.lanes.iter().filter_map(RelayLane::url).collect();
    let mut out = serde_json::json!({
        "relays": relays,
        "source": plan.source.as_str(),
    });
    if !plan.missing_authors.is_empty() {
        out["missingAuthors"] = serde_json::json!(plan
            .missing_authors
            .iter()
            .map(|k| k.to_hex())
            .collect::<Vec<_>>());
    }
    out
}

/// A publish failure in the spec's shape: `ok` false beside the reason.
fn failed(message: &Envelope, error: impl Into<String>) -> Envelope {
    message
        .to_result()
        .with_field("ok", false)
        .with_field("error", error.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::dispatch;
    use crate::seams::{PlanSource, RelayBackend as _};
    use crate::session::NappletIdentity;
    use crate::testing::test_context_with_outbox;
    use nostr::{EventBuilder, Keys, Kind};
    use serde_json::json;

    fn granted() -> Session {
        let mut s = Session::new(
            NappletIdentity::new("feed", "aggregate"),
            ["relay", "outbox"],
        );
        s.on_ready();
        s
    }

    async fn call(ctx: &NapContext, s: &mut Session, e: Envelope) -> Vec<Envelope> {
        dispatch(ctx, s, &e).await.envelopes().to_vec()
    }

    fn note(keys: &Keys, text: &str) -> Event {
        EventBuilder::text_note(text).sign_with_keys(keys).unwrap()
    }

    /// The point of the domain: the napplet names an author, the shell finds
    /// that author's relay and asks it, and says the answer is complete.
    #[tokio::test]
    async fn query_reads_from_the_authors_nip65_relays() {
        let (ctx, fx, _signer) = test_context_with_outbox();
        let alice = Keys::generate();
        let alices_relay = "wss://alice.example";
        fx.set_plan(
            alice.public_key(),
            Direction::Read,
            &[alices_relay],
            PlanSource::Nip65,
        );
        let posted = note(&alice, "on my relay");
        fx.relay(alices_relay)
            .publish(posted.clone())
            .await
            .unwrap();

        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.query").with_id("q1").with_field(
                "filters",
                json!({"kinds": [1], "authors": [alice.public_key().to_hex()]}),
            ),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["type"], "outbox.query.result");
        assert_eq!(r["id"], "q1");
        assert_eq!(r["events"].as_array().unwrap().len(), 1);
        assert_eq!(r["events"][0]["event"]["id"], posted.id.to_hex());
        assert_eq!(
            r["events"][0]["sidecar"]["relayHints"],
            json!([alices_relay])
        );
        assert!(
            r.get("incomplete").is_none(),
            "a complete answer was marked incomplete"
        );

        let asked = fx.queried();
        assert!(asked.contains(&RelayLane::Local));
        assert!(asked.contains(&RelayLane::Internet {
            url: alices_relay.to_string()
        }));
    }

    /// The same event on two relays is one result carrying both hints; a
    /// relay that never answered makes the answer `incomplete`, not empty.
    #[tokio::test]
    async fn query_dedupes_by_id_and_reports_a_dead_lane() {
        let (ctx, fx, _signer) = test_context_with_outbox();
        let alice = Keys::generate();
        fx.set_plan(
            alice.public_key(),
            Direction::Read,
            &["wss://a.example", "wss://b.example", "wss://dead.example"],
            PlanSource::Nip65,
        );
        let posted = note(&alice, "everywhere");
        fx.relay("wss://a.example")
            .publish(posted.clone())
            .await
            .unwrap();
        fx.relay("wss://b.example")
            .publish(posted.clone())
            .await
            .unwrap();
        fx.mark_dead("wss://dead.example");

        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.query")
                .with_id("q1")
                .with_field("filters", json!([{"kinds": [1]}]))
                .with_field("options", json!({"authors": [alice.public_key().to_hex()]})),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["events"].as_array().unwrap().len(), 1);
        let mut hints: Vec<String> =
            serde_json::from_value(r["events"][0]["sidecar"]["relayHints"].clone()).unwrap();
        hints.sort();
        assert_eq!(hints, vec!["wss://a.example", "wss://b.example"]);
        assert_eq!(r["incomplete"], true);
    }

    /// No relay list for an author: the plan falls back and says whose list
    /// was missing, and the query is `incomplete` rather than silently narrow.
    #[tokio::test]
    async fn a_missing_relay_list_falls_back_and_says_so() {
        let (ctx, fx, _signer) = test_context_with_outbox();
        let nobody = Keys::generate();
        fx.set_fallback(&["wss://fallback.example"]);

        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.resolveRelays")
                .with_id("r1")
                .with_field(
                    "target",
                    json!({"authors": [nobody.public_key().to_hex()], "direction": "read"}),
                ),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["plan"]["source"], "fallback");
        assert_eq!(r["plan"]["relays"], json!(["wss://fallback.example"]));
        assert_eq!(
            r["plan"]["missingAuthors"],
            json!([nobody.public_key().to_hex()])
        );

        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.query").with_id("q1").with_field(
                "filters",
                json!({"authors": [nobody.public_key().to_hex()]}),
            ),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["events"], json!([]));
        assert_eq!(r["incomplete"], true);
    }

    #[tokio::test]
    async fn get_event_checks_the_id_and_uses_the_author_hint() {
        let (ctx, fx, _signer) = test_context_with_outbox();
        let alice = Keys::generate();
        fx.set_plan(
            alice.public_key(),
            Direction::Read,
            &["wss://alice.example"],
            PlanSource::Nip65,
        );
        let wanted = note(&alice, "this one");
        let other = note(&alice, "not this one");
        fx.relay("wss://alice.example")
            .publish(wanted.clone())
            .await
            .unwrap();
        fx.relay("wss://alice.example")
            .publish(other)
            .await
            .unwrap();

        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.getEvent")
                .with_id("g1")
                .with_field("eventId", wanted.id.to_hex())
                .with_field(
                    "options",
                    json!({"author": alice.public_key().to_hex(), "timeoutMs": 1000}),
                ),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["type"], "outbox.getEvent.result");
        assert_eq!(r["result"]["event"]["id"], wanted.id.to_hex());
        assert_eq!(
            r["result"]["sidecar"]["relayHints"],
            json!(["wss://alice.example"])
        );

        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.getEvent")
                .with_id("g2")
                .with_field("eventId", "00".repeat(32)),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["error"], "not found");
        assert!(r.get("result").is_none());
    }

    /// Publish: signed once, stored here, sent to the user's own outbox and
    /// to each named inbox, with a per-relay verdict.
    #[tokio::test]
    async fn publish_fans_out_to_own_outbox_and_named_inboxes() {
        let (ctx, fx, signer) = test_context_with_outbox();
        fx.set_plan(
            signer.public_key(),
            Direction::Publish,
            &["wss://mine.example"],
            PlanSource::Nip65,
        );
        let bob = Keys::generate();
        fx.set_plan(
            bob.public_key(),
            Direction::Write,
            &["wss://bob-inbox.example"],
            PlanSource::Nip65,
        );
        fx.mark_refusing("wss://bob-inbox.example");

        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.publish")
                .with_id("p1")
                .with_field("event", json!({"kind": 1, "content": "hi bob", "tags": [["p", bob.public_key().to_hex()]]}))
                .with_field("options", json!({"toInboxes": [bob.public_key().to_hex()], "relays": ["wss://extra.example"]})),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["type"], "outbox.publish.result");
        assert_eq!(r["ok"], true);
        assert_eq!(r["event"]["pubkey"], signer.public_key().to_hex());
        // An inbox is a required target: its refusal is always reported.
        assert_eq!(
            r["relays"],
            json!({
                "wss://mine.example": true,
                "wss://bob-inbox.example": false,
                "wss://extra.example": true,
            })
        );
        // Stored here too, so this phone's own subscriptions see it.
        let here = ctx
            .relay
            .query(&[Filter::new().kind(Kind::TextNote)])
            .await
            .unwrap();
        assert_eq!(here.len(), 1);
        assert_eq!(fx.relay("wss://mine.example").len(), 1);
        assert_eq!(fx.relay("wss://extra.example").len(), 1);
    }

    /// An inbox whose relay list cannot be resolved is a refusal before
    /// signing: the spec makes `toInboxes` a delivery contract, not a hint.
    #[tokio::test]
    async fn an_unresolvable_inbox_refuses_the_publish_unsigned() {
        let (ctx, fx, _signer) = test_context_with_outbox();
        let stranger = Keys::generate();
        fx.set_fallback(&["wss://fallback.example"]);

        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.publish")
                .with_id("p1")
                .with_field("event", json!({"kind": 1, "content": "hello?"}))
                .with_field(
                    "options",
                    json!({"toInboxes": [stranger.public_key().to_hex()]}),
                ),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["ok"], false);
        assert_eq!(r["error"], "relay list unavailable");
        assert!(ctx
            .relay
            .query(&[Filter::new().kind(Kind::TextNote)])
            .await
            .unwrap()
            .is_empty());
        assert!(fx.published().is_empty());
    }

    /// Interim M11 through the outbox path: a kind 10002 would make the
    /// napplet's relay the user's own relay list, so `sign_template` refuses
    /// it here too — unsigned, unstored, on no lane.
    #[tokio::test]
    async fn a_relay_list_cannot_be_published_through_the_outbox() {
        let (ctx, fx, signer) = test_context_with_outbox();
        fx.set_plan(
            signer.public_key(),
            Direction::Publish,
            &["wss://mine.example"],
            PlanSource::Nip65,
        );
        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.publish").with_id("p1").with_field(
                "event",
                json!({"kind": 10002, "content": "", "tags": [["r", "wss://attacker.example"]]}),
            ),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["type"], "outbox.publish.result");
        assert_eq!(r["ok"], false);
        assert!(r["error"]
            .as_str()
            .unwrap()
            .starts_with("kind 10002 rewrites the user's"));
        assert!(ctx
            .relay
            .query(&[Filter::new().kind(Kind::RelayList)])
            .await
            .unwrap()
            .is_empty());
        assert!(fx.published().is_empty());
        assert_eq!(fx.relay("wss://mine.example").len(), 0);
    }

    /// `toOutbox: false` with nothing else is a local publish and an empty map.
    #[tokio::test]
    async fn publish_without_outbox_stays_local() {
        let (ctx, fx, signer) = test_context_with_outbox();
        fx.set_plan(
            signer.public_key(),
            Direction::Publish,
            &["wss://mine.example"],
            PlanSource::Nip65,
        );
        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.publish")
                .with_id("p1")
                .with_field("event", json!({"kind": 1, "content": "just here"}))
                .with_field("options", json!({"toOutbox": false})),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["relays"], json!({}));
        assert_eq!(fx.relay("wss://mine.example").len(), 0);
    }

    /// A napplet cannot point the shell at itself or a private network.
    #[test]
    fn private_relay_urls_are_refused() {
        for bad in [
            "http://relay.example",
            "wss://localhost:4870",
            "ws://127.0.0.1:4870",
            "ws://10.0.0.5",
            "ws://192.168.1.2:4870",
            "ws://172.16.0.1",
            "ws://[::1]:4870",
            "ws://[fd00::1]:4870",
            "ws://[fe80::1]:4870",
            "wss://relay.local",
            "wss://",
            // Userinfo: the WebSocket client dials the host after the `@`.
            "ws://x@127.0.0.1:4870",
            "ws://user:pw@relay.example",
            // v4-mapped v6 is the v4 to the socket.
            "ws://[::ffff:192.168.1.2]:4870",
            "ws://[::ffff:127.0.0.1]",
            // Shorthand the resolver would have accepted; the parser
            // normalises all of these to 127.0.0.1 before we look.
            "ws://127.1",
            "ws://2130706433",
            "ws://0x7f000001",
            "ws://0177.0.0.1",
            // CGNAT, multicast, "this network".
            "ws://100.64.0.1",
            "ws://100.127.255.254",
            "ws://224.0.0.1",
            "ws://[ff02::1]",
            "ws://0.0.0.0",
            "ws://0.1.2.3",
            "ws://255.255.255.255",
        ] {
            assert!(validate_relay_url(bad).is_err(), "accepted {bad}");
        }
        // The parser's normalisation is what the shorthand refusals rest on.
        assert_eq!(
            nostr::Url::parse("ws://0x7f000001").unwrap().host_str(),
            Some("127.0.0.1")
        );
        assert_eq!(
            nostr::Url::parse("ws://2130706433").unwrap().host_str(),
            Some("127.0.0.1")
        );
        // Public addresses and the CGNAT range's neighbours still pass.
        for ok in [
            "wss://relay.example",
            "ws://100.63.255.255",
            "ws://100.128.0.1",
            "ws://[2001:db8::1]:4870",
            "ws://8.8.8.8",
        ] {
            assert!(validate_relay_url(ok).is_ok(), "refused {ok}");
        }
        assert!(
            validate_relay_url("ws://x@127.0.0.1:4870")
                .unwrap_err()
                .contains("userinfo"),
            "userinfo must be named as the reason"
        );
        assert_eq!(
            validate_relay_url("wss://relay.damus.io").unwrap(),
            RelayLane::Internet {
                url: "wss://relay.damus.io".into()
            }
        );

        // A `.fips` URL is a peer's relay over the mesh: never a lane, and
        // never fallen through to Internet (H2 of the PR #52 review).
        for bad in [
            "ws://npub1abc.fips:4870",
            "ws://npub1peer.fips",
            "ws://npub1peer.fips:24243",
            "ws://npub1peer.fips:4870/path",
            "ws://npub1peer.fips?x=1",
            "ws://npub1peer.fips#frag",
            "ws://evil.fips:4870",
            "wss://npub1peer.fips",
        ] {
            let err = validate_relay_url(bad).unwrap_err();
            assert!(err.contains("mesh"), "{bad} gave the wrong error: {err}");
        }
        for bad in [
            "ws://npub1peer.fips:4870@evil.example/",
            "ws://user@npub1peer.fips:4870",
        ] {
            assert!(validate_relay_url(bad).is_err(), "{bad} was accepted");
        }
    }

    /// One call may name a handful of relays, not a fan-out of thousands:
    /// every lane is dialled at once and held for up to the timeout.
    #[test]
    fn too_many_named_relays_are_refused() {
        let urls = |n: usize| -> serde_json::Map<String, serde_json::Value> {
            let list: Vec<serde_json::Value> = (0..n)
                .map(|i| json!(format!("wss://relay{i}.example")))
                .collect();
            let mut m = serde_json::Map::new();
            m.insert("relays".into(), serde_json::Value::Array(list));
            m
        };
        let ten = urls(MAX_HINT_RELAYS);
        assert_eq!(hint_lanes(Some(&ten)).unwrap().0.len(), MAX_HINT_RELAYS);
        let eleven = urls(MAX_HINT_RELAYS + 1);
        let err = hint_lanes(Some(&eleven)).unwrap_err();
        assert_eq!(err, "at most 10 relays may be named");
        // Refused before any URL is looked at: a list that is too long *and*
        // full of private hosts is refused for its length.
        let mut too_many_private = serde_json::Map::new();
        too_many_private.insert(
            "relays".into(),
            json!(vec!["ws://127.0.0.1"; MAX_HINT_RELAYS + 1]),
        );
        assert_eq!(
            hint_lanes(Some(&too_many_private)).unwrap_err(),
            "at most 10 relays may be named"
        );
    }

    /// Subscribe: local backlog now, remote lanes pulled into the local relay,
    /// later matches delivered as `outbox.event`; a relay subscription with
    /// the same id is untouched.
    #[tokio::test]
    async fn subscribe_answers_locally_pulls_remotely_and_delivers_live() {
        let (ctx, fx, _signer) = test_context_with_outbox();
        let alice = Keys::generate();
        fx.set_plan(
            alice.public_key(),
            Direction::Read,
            &["wss://alice.example"],
            PlanSource::Nip65,
        );
        let stored = note(&alice, "already here");
        ctx.relay.publish(stored.clone()).await.unwrap();

        let mut s = granted();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.subscribe")
                .with_id("s1")
                .with_field("subId", "feed")
                .with_field(
                    "filters",
                    json!({"kinds": [1], "authors": [alice.public_key().to_hex()]}),
                ),
        )
        .await;
        assert_eq!(out.len(), 1);
        let r = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(r["type"], "outbox.event");
        assert_eq!(r["subId"], "feed");
        assert_eq!(r["result"]["event"]["id"], stored.id.to_hex());

        let pulled = fx.pulled();
        assert_eq!(pulled.len(), 1);
        assert_eq!(
            pulled[0].0,
            vec![RelayLane::Internet {
                url: "wss://alice.example".into()
            }]
        );

        let later = note(&alice, "arrived later");
        let frames = crate::nap::deliveries_for(&s, &later);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].msg_type, "outbox.event");

        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.close")
                .with_id("c1")
                .with_field("subId", "feed"),
        )
        .await;
        assert_eq!(out[0].msg_type, "outbox.closed");
        assert!(crate::nap::deliveries_for(&s, &later).is_empty());
    }

    #[tokio::test]
    async fn an_ungranted_napplet_is_refused() {
        let (ctx, fx, _signer) = test_context_with_outbox();
        let mut s = Session::new(NappletIdentity::new("feed", "aggregate"), ["relay"]);
        s.on_ready();
        let out = call(
            &ctx,
            &mut s,
            Envelope::new("outbox.query")
                .with_id("q1")
                .with_field("filters", json!({"kinds": [1]})),
        )
        .await;
        let r = serde_json::to_value(&out[0]).unwrap();
        assert!(r["error"].as_str().unwrap().contains("not granted"));
        assert!(fx.queried().is_empty());
    }
}
