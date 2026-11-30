//! The four trait seams `nsite-deck` reaches everything else through. It names no
//! concrete relay, blob store, or transport — these are the boundaries the host
//! app (`myco-core`) plugs `myco-relay` / `myco-blossom` / a FIPS-or-IP source
//! into. See `docs/design/nsite/nsite-layer.md` §1.
//!
//! - **storage:** [`RelayBackend`] (manifest events) + [`BlobStore`] (blobs by sha256).
//! - **transport:** [`PeerSource`] (pull) + [`FanoutSink`] (push) — the latter is a
//!   P3 no-op stub here.

use async_trait::async_trait;
use nostr::{Event, Filter, Kind, PublicKey};

/// Stores and queries events (a plain NIP-01 relay). The default is the embedded
/// `myco-relay`; an alternate impl forwards to any other relay — Citrine on the
/// same device, a strfry on the LAN — which is the whole point of keeping this
/// surface to verbs every relay already speaks.
///
/// Replaceable semantics (newest per `(kind, author)` for 15128, per
/// `(kind, author, d-tag)` for 35128) are the backend's responsibility, because
/// they are NIP-01's, not ours.
#[async_trait]
pub trait RelayBackend: Send + Sync {
    /// Store an already-signed, already-verified event.
    ///
    /// Idempotent: a relay dedups by id and collapses replaceable slots on its
    /// own, so re-publishing is a no-op and there is nothing useful to report
    /// back. Deliberately no "was it new?" answer — NIP-01's `OK true` covers
    /// accept and duplicate alike, so no arbitrary backend could supply one, and
    /// nothing should depend on it (`reference/thinning-custom-relay.md`, D2).
    async fn publish(&self, event: Event) -> anyhow::Result<()>;

    /// Events matching any of `filters` — a `REQ` read to `EOSE`.
    ///
    /// Takes real [`nostr::Filter`]s rather than a hand-rolled subset, so the
    /// query surface is exactly NIP-01's: `since`, `until`, ids, and general tag
    /// matching all work, and a remote backend needs no translation layer.
    async fn query(&self, filters: &[Filter]) -> anyhow::Result<Vec<Event>>;
}

/// Operations with no NIP-01 expression, which therefore cannot be required of
/// an arbitrary backend.
///
/// The embedded store implements this; a remote relay generally will not. Where
/// it is absent the UI reports the operation as unavailable rather than silently
/// doing nothing (`reference/thinning-custom-relay.md`, D4).
#[async_trait]
pub trait AdminBackend: Send + Sync {
    /// Drop every stored event (the dev/test wipe; `WipeStores`).
    async fn wipe(&self) -> anyhow::Result<()>;
}

/// Cap a multi-filter answer the way NIP-01 does: each filter's `limit` is
/// its own. `events` must be newest first; an event stays if it is among the
/// newest `limit` of some filter that matches it, or matches a filter with no
/// limit. One that matches none of `filters` by [`Filter::match_event`] is
/// kept — the store that returned it matched it, and a matcher gap must not
/// lose it.
///
/// Truncating to the smallest limit, as this used to be done, let a feed's
/// `{kinds: [1], limit: 50}` cut away every profile its `{kinds: [0]}` asked
/// for in the same `REQ`.
pub fn cap_per_filter(events: &mut Vec<Event>, filters: &[Filter]) {
    if filters.iter().all(|f| f.limit.is_none()) {
        return;
    }
    let mut taken = vec![0usize; filters.len()];
    events.retain(|event| {
        let mut matched = false;
        let mut keep = false;
        for (i, filter) in filters.iter().enumerate() {
            if !filter.match_event(event, nostr::filter::MatchEventOptions::new()) {
                continue;
            }
            matched = true;
            match filter.limit {
                None => keep = true,
                Some(limit) if taken[i] < limit => {
                    taken[i] += 1;
                    keep = true;
                }
                Some(_) => {}
            }
        }
        keep || !matched
    });
}

/// The newest event in a replaceable slot: `kind` + `author`, plus the `d-tag`
/// for parameterized-replaceable (35128). `d_tag = None` selects the root (15128)
/// slot.
///
/// A helper over [`RelayBackend::query`] rather than a backend method: it is an
/// ordinary filter, and every relay can already answer it.
pub async fn newest_in_slot(
    relay: &dyn RelayBackend,
    kind: u16,
    author: &PublicKey,
    d_tag: Option<&str>,
) -> anyhow::Result<Option<Event>> {
    let mut filter = Filter::new().kind(Kind::from(kind)).author(*author);
    if let Some(d) = d_tag {
        filter = filter.identifier(d);
    }
    let found = relay.query(&[filter]).await?;
    // Ordering is not guaranteed. Select in one pass rather than sorting the
    // whole answer (and allocating stable-sort scratch space) for a single row.
    // `identifier()` matches a `#d` tag, which for a root manifest is absent
    // entirely — filter that out, or a named site could answer for the root slot.
    //
    // Deliberately **no `limit`** on the filter. A relay applies its limit before
    // this filter runs, so one row that we then reject would be the only chance
    // we got: the slot would read as empty while a matching event sat behind the
    // cut. The slot holds one event by definition, so a limit bought nothing and
    // cost correctness (`reference/thinning-custom-relay.md`, D3).
    Ok(found
        .into_iter()
        .filter(|e| event_d_tag(e) == d_tag)
        .reduce(|newest, event| {
            // Strict comparison preserves the old stable sort's first-in-answer
            // tie break; Iterator::max_by_key would instead keep the last tie.
            if event.created_at > newest.created_at {
                event
            } else {
                newest
            }
        }))
}

/// The `d` tag value of an event, if it has one.
fn event_d_tag(event: &Event) -> Option<&str> {
    event.tags.iter().find_map(|t| {
        let s = t.as_slice();
        (s.first().map(String::as_str) == Some("d"))
            .then(|| s.get(1).map(String::as_str))
            .flatten()
    })
}

/// A content-addressed blob store keyed by lowercase-hex sha256. Blobs are
/// immutable and self-authenticating (the hash *is* the identity), so the store
/// verifies `sha256(bytes) == name` on read and write and needs no signatures.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Existence check (a `HEAD`), used by the "all referenced blobs present?"
    /// gate before serving a site.
    async fn has(&self, sha256_hex: &str) -> bool;

    /// Fetch a blob by its sha256 hex; `None` if absent. Implementations verify
    /// the bytes hash to `sha256_hex` and treat a mismatch as absent/corrupt.
    async fn get(&self, sha256_hex: &str) -> anyhow::Result<Option<Vec<u8>>>;

    /// Fetch exactly `length` bytes starting at `offset`. `None` means the blob
    /// is absent or no longer contains the entire requested interval. Invalid
    /// (overflowing or unrepresentable) intervals return an error. A zero-length
    /// interval is allowed at EOF. The default keeps existing backends compatible
    /// by reading the full blob; disk/remote backends should override this to bound
    /// I/O and allocation. Like `get`, this reads immutable, verified-on-write data.
    async fn get_range(
        &self,
        sha256_hex: &str,
        offset: u64,
        length: u64,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| anyhow::anyhow!("blob range overflow"))?;
        let start = usize::try_from(offset)?;
        let end = usize::try_from(end)?;
        let Some(bytes) = self.get(sha256_hex).await? else {
            return Ok(None);
        };
        Ok(bytes.get(start..end).map(<[u8]>::to_vec))
    }

    /// The size in bytes of a stored blob; `None` if absent.
    ///
    /// Lets a caller with a size cap refuse a blob before reading it. The
    /// default reads the blob and measures it, which is correct for a store
    /// that holds bytes in memory anyway; a store on disk should answer from
    /// metadata instead.
    async fn size(&self, sha256_hex: &str) -> anyhow::Result<Option<u64>> {
        Ok(self.get(sha256_hex).await?.map(|bytes| bytes.len() as u64))
    }

    /// Store bytes, keyed by `sha256(bytes)`; returns the sha256 hex.
    async fn put(&self, bytes: &[u8]) -> anyhow::Result<String>;

    /// Drop every blob (the dev/test wipe; `WipeStores`).
    async fn wipe(&self) -> anyhow::Result<()>;
}

/// Pull / reconcile a manifest + blobs from some reachable source. The default
/// (P2) is an IP source over public relays/Blossom; the FIPS-peer source (P3)
/// implements the same trait. The sync engine calls these; it does not care how
/// the bytes arrive.
#[async_trait]
pub trait PeerSource: Send + Sync {
    /// Fetch the author's signed manifest event (root or named).
    async fn fetch_manifest(
        &self,
        author: &PublicKey,
        d_tag: Option<&str>,
    ) -> anyhow::Result<Option<Event>>;

    /// Fetch one blob by sha256 hex. `servers` are the manifest's `["server",…]`
    /// hints (online fallback); a FIPS source ignores them.
    async fn fetch_blob(
        &self,
        sha256_hex: &str,
        servers: &[String],
    ) -> anyhow::Result<Option<Vec<u8>>>;

    /// Blob servers `author` itself says it uses (BUD-03's kind 10063), as
    /// this source knows them — asked after the manifest's own `["server",…]`
    /// hints. The default knows none; a FIPS source has no use for them.
    async fn author_servers(&self, _author: &PublicKey) -> Vec<String> {
        Vec::new()
    }
}

/// Push an accepted manifest to connected peers (the propagator's fanout). The
/// relay itself never fans out. **P3** — the default impl is a no-op so
/// `nsite-deck` compiles against all four seams in P2.
#[async_trait]
pub trait FanoutSink: Send + Sync {
    async fn broadcast(&self, _event: &Event) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A `FanoutSink` that drops everything — the P2 default until the P3 propagator
/// lands.
pub struct NoopFanout;

#[async_trait]
impl FanoutSink for NoopFanout {}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;

    /// A relay that honours `limit` strictly and returns the *oldest* match
    /// first — both behaviours a real relay is free to have, and both of which
    /// the embedded store happens not to have.
    struct AwkwardRelay {
        events: Mutex<Vec<Event>>,
    }

    #[async_trait]
    impl RelayBackend for AwkwardRelay {
        async fn publish(&self, event: Event) -> anyhow::Result<()> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }

        async fn query(&self, filters: &[Filter]) -> anyhow::Result<Vec<Event>> {
            let events = self.events.lock().unwrap();
            let mut out: Vec<Event> = events
                .iter()
                .filter(|e| {
                    filters
                        .iter()
                        .any(|f| f.match_event(e, nostr::filter::MatchEventOptions::new()))
                })
                .cloned()
                .collect();
            out.sort_by_key(|e| e.created_at); // oldest first
            if let Some(limit) = filters.iter().filter_map(|f| f.limit).min() {
                out.truncate(limit);
            }
            Ok(out)
        }
    }

    fn manifest(keys: &nostr::Keys, kind: u16, d: Option<&str>, at: u64) -> Event {
        let mut tags = Vec::new();
        if let Some(d) = d {
            tags.push(nostr::Tag::identifier(d.to_string()));
        }
        nostr::EventBuilder::new(nostr::Kind::from(kind), "")
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(at))
            .sign_with_keys(keys)
            .unwrap()
    }

    /// The root slot must be found even when the relay's own `limit` would have
    /// handed back something else first.
    ///
    /// `newest_in_slot` filters by `d` tag *after* the query, so any limit the
    /// relay applies is spent before that filter runs. With `limit(1)` a single
    /// unwanted row was the only chance we got, and the slot read as empty while
    /// the wanted event sat behind the cut. The embedded store never showed this
    /// because it does not emit a root manifest carrying a `d` tag — a different
    /// relay is under no such obligation.
    #[tokio::test]
    async fn a_relays_limit_cannot_hide_the_wanted_event() {
        let keys = nostr::Keys::generate();
        let relay = AwkwardRelay {
            events: Mutex::new(Vec::new()),
        };

        // A stray root-kind event carrying a `d` tag, older so it sorts first on
        // a relay that returns oldest-first, plus the root manifest we want.
        relay
            .publish(manifest(
                &keys,
                crate::model::KIND_ROOT,
                Some("stray"),
                1_000,
            ))
            .await
            .unwrap();
        let wanted = manifest(&keys, crate::model::KIND_ROOT, None, 2_000);
        relay.publish(wanted.clone()).await.unwrap();

        let got = newest_in_slot(&relay, crate::model::KIND_ROOT, &keys.public_key(), None)
            .await
            .unwrap();
        assert_eq!(
            got.map(|e| e.id),
            Some(wanted.id),
            "the root manifest must be found even though another row sorted ahead of it"
        );
    }

    /// The named slot still resolves by its `d` tag, and does not answer for a
    /// different one.
    #[tokio::test]
    async fn a_named_slot_resolves_by_its_d_tag() {
        let keys = nostr::Keys::generate();
        let relay = AwkwardRelay {
            events: Mutex::new(Vec::new()),
        };
        let blog = manifest(&keys, crate::model::KIND_NAMED, Some("blog"), 1_000);
        relay.publish(blog.clone()).await.unwrap();
        relay
            .publish(manifest(
                &keys,
                crate::model::KIND_NAMED,
                Some("notes"),
                2_000,
            ))
            .await
            .unwrap();

        let got = newest_in_slot(
            &relay,
            crate::model::KIND_NAMED,
            &keys.public_key(),
            Some("blog"),
        )
        .await
        .unwrap();
        assert_eq!(got.map(|e| e.id), Some(blog.id));

        let absent = newest_in_slot(
            &relay,
            crate::model::KIND_NAMED,
            &keys.public_key(),
            Some("missing"),
        )
        .await
        .unwrap();
        assert!(absent.is_none());
    }
}
