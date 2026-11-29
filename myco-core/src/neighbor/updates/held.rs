//! The napplets installed here, exposed to linked neighbors where this
//! device shares `napplet-updates`: answered when asked, never pushed.

use std::sync::Arc;

use nostr::{Event, PublicKey};

use super::super::Neighbors;

/// The napplets installed on this device — in the Library, with the
/// version's manifest stored and its files in storage — exposed to linked
/// neighbors in each neighborhood where it shares `napplet-updates`.
/// Nothing is pushed: a neighbor's backlog request is answered with the
/// manifests, and its blob request with their `index.html` and icon. Nothing
/// else in storage is reachable this way: not a napplet only cached here,
/// nor any other file of an installed one.
pub struct HeldNapplets {
    /// Manifests: kept and cached, read as one.
    pub relay: Arc<dyn nsite_deck::RelayBackend>,
    /// Files: kept and cached, read as one.
    pub blobs: Arc<dyn nsite_deck::BlobStore>,
    /// The napplet slots installed now.
    pub installed: Installed,
}

/// The napplet slots installed now, read when asked: author and `d` tag
/// (`None` for an author's root napplet).
pub type Installed = Arc<dyn Fn() -> Vec<(PublicKey, Option<String>)> + Send + Sync>;

/// The napplet manifest kinds that name a slot.
fn napplet_kinds() -> [nostr::Kind; 2] {
    [
        nostr::Kind::from(myco_napplet_runtime::KIND_ROOT),
        nostr::Kind::from(myco_napplet_runtime::KIND_NAMED),
    ]
}

impl HeldNapplets {
    /// The installed napplets' manifests among `events`.
    fn installed_among(
        events: Vec<Event>,
        installed: &[(PublicKey, Option<String>)],
    ) -> Vec<myco_napplet_runtime::NappletManifest> {
        events
            .into_iter()
            .filter_map(|e| myco_napplet_runtime::NappletManifest::from_event(e).ok())
            .filter(|m| {
                installed
                    .iter()
                    .any(|(author, d)| *author == m.author && *d == m.d_tag)
            })
            .collect()
    }

    /// Installed napplets' manifests matching `filters` whose entry file is
    /// here.
    pub async fn manifests(&self, filters: &[nostr::Filter]) -> Vec<Event> {
        let narrowed: Vec<nostr::Filter> = filters
            .iter()
            .filter_map(|f| {
                let kinds: Vec<nostr::Kind> = match &f.kinds {
                    Some(asked) => napplet_kinds()
                        .into_iter()
                        .filter(|k| asked.contains(k))
                        .collect(),
                    None => napplet_kinds().to_vec(),
                };
                (!kinds.is_empty()).then(|| f.clone().kinds(kinds))
            })
            .collect();
        if narrowed.is_empty() {
            return Vec::new();
        }
        let found = self.relay.query(&narrowed).await.unwrap_or_default();
        let mut out = Vec::new();
        for m in Self::installed_among(found, &(self.installed)()) {
            if self.blobs.has(&m.artifact).await {
                out.push(m.event);
            }
        }
        out
    }

    /// A file of a napplet installed here: its `index.html` or icon.
    pub async fn file(&self, sha256: &str) -> Option<Vec<u8>> {
        if !self.names(sha256).await {
            return None;
        }
        self.blobs.get(sha256).await.ok().flatten()
    }

    /// Whether a file of a napplet held here is in storage, without reading it.
    pub async fn has_file(&self, sha256: &str) -> bool {
        self.names(sha256).await && self.blobs.has(sha256).await
    }

    /// Whether some installed napplet's manifest names `sha256` as its
    /// entry or icon.
    async fn names(&self, sha256: &str) -> bool {
        let installed = (self.installed)();
        if installed.is_empty() {
            return false;
        }
        let all = [nostr::Filter::new()
            .kinds(napplet_kinds())
            .authors(installed.iter().map(|(author, _)| *author))];
        let found = self.relay.query(&all).await.unwrap_or_default();
        Self::installed_among(found, &(self.installed)())
            .into_iter()
            .any(|m| m.artifact == sha256 || m.icon.as_ref().is_some_and(|i| i.sha256 == sha256))
    }
}

impl Neighbors {
    /// Expose the napplets this device holds. Set once by the runtime.
    pub fn set_held(&self, held: HeldNapplets) {
        let _ = self.held.set(Arc::new(held));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use myco_napplet_runtime::testing::NappletBuilder;
    use nostr::{Filter, Keys};
    use nsite_deck::{
        testing::{MemBlobs, MemRelay},
        RelayBackend,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    #[derive(Default)]
    struct CountingRelay {
        // MemRelay's replaceable slots recognize nsite kinds, not napplet
        // kinds. Keep each fixture in its own real relay so same-author
        // napplet slots are all present when testing the query filter.
        inner: Mutex<Vec<Arc<MemRelay>>>,
        queries: Mutex<Vec<Vec<Filter>>>,
        returned: AtomicUsize,
        fail: std::sync::atomic::AtomicBool,
        on_query: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    }

    #[async_trait::async_trait]
    impl RelayBackend for CountingRelay {
        async fn publish(&self, event: Event) -> anyhow::Result<()> {
            let relay = Arc::new(MemRelay::new());
            relay.publish(event).await?;
            self.inner.lock().unwrap().push(relay);
            Ok(())
        }
        async fn query(&self, filters: &[Filter]) -> anyhow::Result<Vec<Event>> {
            self.queries.lock().unwrap().push(filters.to_vec());
            if let Some(callback) = self.on_query.lock().unwrap().as_ref() {
                callback();
            }
            anyhow::ensure!(!self.fail.load(Ordering::SeqCst), "relay unavailable");
            let relays = self.inner.lock().unwrap().clone();
            let mut events = Vec::new();
            for relay in relays {
                events.extend(relay.query(filters).await?);
            }
            self.returned.fetch_add(events.len(), Ordering::SeqCst);
            Ok(events)
        }
    }

    async fn assert_file(held: &HeldNapplets, bytes: &[u8], allowed: bool) {
        let hash = nsite_deck::sync::sha256_hex(bytes);
        assert_eq!(held.has_file(&hash).await, allowed);
        assert_eq!(held.file(&hash).await, allowed.then(|| bytes.to_vec()));
    }

    #[tokio::test]
    async fn blob_authorization_preserves_exact_slots_validity_and_storage() {
        use nsite_deck::BlobStore;
        let keys = Keys::generate();
        let relay = Arc::new(CountingRelay::default());
        let blobs = Arc::new(MemBlobs::new());
        let icon = blobs.put(b"icon").await.unwrap();
        let fixtures = [
            (
                NappletBuilder::new()
                    .keys(keys.clone())
                    .d_tag(Some("installed"))
                    .files(&[("/index.html", b"entry")])
                    .icon(&icon, "image/png")
                    .build(),
                true,
            ),
            (
                NappletBuilder::new()
                    .keys(keys.clone())
                    .d_tag(Some("cached"))
                    .files(&[("/index.html", b"cached")])
                    .build(),
                false,
            ),
            (
                NappletBuilder::new()
                    .keys(keys.clone())
                    .kind(myco_napplet_runtime::KIND_ROOT)
                    .files(&[("/index.html", b"root")])
                    .build(),
                false,
            ),
            (
                NappletBuilder::new()
                    .d_tag(Some("installed"))
                    .files(&[("/index.html", b"other author")])
                    .build(),
                false,
            ),
            (
                NappletBuilder::new()
                    .keys(keys.clone())
                    .kind(myco_napplet_runtime::KIND_SNAPSHOT)
                    .files(&[("/index.html", b"snapshot")])
                    .build(),
                false,
            ),
            (
                NappletBuilder::new()
                    .keys(keys.clone())
                    .d_tag(Some("invalid"))
                    .files(&[("/index.html", b"invalid")])
                    .description("")
                    .build(),
                false,
            ),
        ];
        let held = HeldNapplets {
            relay: relay.clone(),
            blobs: blobs.clone(),
            installed: Arc::new(move || {
                vec![
                    (keys.public_key(), Some("installed".into())),
                    (keys.public_key(), Some("invalid".into())),
                ]
            }),
        };
        for (fixture, _) in &fixtures {
            relay.publish(fixture.manifest.clone()).await.unwrap();
            for (_, bytes) in &fixture.blobs {
                blobs.put(bytes).await.unwrap();
            }
        }
        for (fixture, allowed) in &fixtures {
            assert_file(&held, fixture.index_bytes(), *allowed).await;
        }
        assert_file(&held, b"icon", true).await;
        blobs.put(b"unreferenced").await.unwrap();
        assert_file(&held, b"unreferenced", false).await;
        blobs.wipe().await.unwrap();
        assert_file(&held, b"entry", false).await;
        assert_file(&held, b"icon", false).await;
    }

    #[tokio::test]
    async fn installed_removal_during_query_denies_files_and_next_call_is_fresh() {
        use nsite_deck::BlobStore;
        let fixture = NappletBuilder::new()
            .kind(myco_napplet_runtime::KIND_ROOT)
            .build();
        let slots = Arc::new(Mutex::new(vec![(fixture.author, None)]));
        let relay = Arc::new(CountingRelay::default());
        relay.publish(fixture.manifest.clone()).await.unwrap();
        let blobs = Arc::new(MemBlobs::new());
        let hash = blobs.put(fixture.index_bytes()).await.unwrap();
        *relay.on_query.lock().unwrap() = Some(Arc::new({
            let slots = slots.clone();
            move || {
                slots.lock().unwrap().clear();
            }
        }));
        let held = HeldNapplets {
            relay: relay.clone(),
            blobs,
            installed: Arc::new({
                let slots = slots.clone();
                move || slots.lock().unwrap().clone()
            }),
        };
        let has_file = held.has_file(&hash).await;
        slots.lock().unwrap().push((fixture.author, None));
        let file = held.file(&hash).await;
        assert_eq!((has_file, file), (false, None));
        assert!(!held.has_file(&hash).await);
        assert_eq!(relay.queries.lock().unwrap().len(), 2);

        *relay.on_query.lock().unwrap() = None;
        slots.lock().unwrap().push((fixture.author, None));
        assert_file(&held, fixture.index_bytes(), true).await;
        slots.lock().unwrap().clear();
        assert_file(&held, fixture.index_bytes(), false).await;
    }

    #[tokio::test]
    async fn relay_errors_fail_closed_for_entry_and_icon() {
        use nsite_deck::BlobStore;
        let relay = Arc::new(CountingRelay::default());
        let blobs = Arc::new(MemBlobs::new());
        let icon = blobs.put(b"icon").await.unwrap();
        let fixture = NappletBuilder::new().icon(&icon, "image/png").build();
        relay.publish(fixture.manifest.clone()).await.unwrap();
        blobs.put(fixture.index_bytes()).await.unwrap();
        let held = HeldNapplets {
            relay: relay.clone(),
            blobs,
            installed: Arc::new(move || vec![(fixture.author, Some("fixture".into()))]),
        };
        relay.fail.store(true, Ordering::SeqCst);
        assert_file(&held, b"icon", false).await;
        assert_file(&held, &fixture.blobs[0].1, false).await;
    }

    #[tokio::test]
    async fn manifests_keep_caller_filters_and_entry_presence_gate() {
        use nsite_deck::BlobStore;
        let fixture = NappletBuilder::new().build();
        let relay = Arc::new(CountingRelay::default());
        relay.publish(fixture.manifest.clone()).await.unwrap();
        let blobs = Arc::new(MemBlobs::new());
        let held = HeldNapplets {
            relay: relay.clone(),
            blobs: blobs.clone(),
            installed: Arc::new(move || vec![(fixture.author, Some("fixture".into()))]),
        };
        let filter = Filter::new()
            .author(fixture.author)
            .identifier("fixture")
            .limit(3);
        assert!(held
            .manifests(std::slice::from_ref(&filter))
            .await
            .is_empty());
        blobs.put(fixture.index_bytes()).await.unwrap();
        assert_eq!(
            held.manifests(std::slice::from_ref(&filter)).await,
            vec![fixture.manifest]
        );
        assert_eq!(
            relay.queries.lock().unwrap()[0],
            vec![filter.kinds(napplet_kinds())]
        );
        let before = relay.queries.lock().unwrap().len();
        assert!(held
            .manifests(&[Filter::new().kind(nostr::Kind::TextNote)])
            .await
            .is_empty());
        assert_eq!(relay.queries.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn empty_installed_slots_skip_blob_authorization_query() {
        let relay = Arc::new(CountingRelay::default());
        let held = HeldNapplets {
            relay: relay.clone(),
            blobs: Arc::new(MemBlobs::new()),
            installed: Arc::new(Vec::new),
        };
        assert_eq!(held.file("absent").await, None);
        assert!(!held.has_file("absent").await);
        assert!(
            relay.queries.lock().unwrap().is_empty(),
            "an empty library must not query the relay"
        );
    }

    #[tokio::test]
    async fn blob_authorization_queries_only_distinct_installed_authors() {
        let relay = Arc::new(CountingRelay::default());
        let keys = Keys::generate();
        let root = NappletBuilder::new()
            .keys(keys.clone())
            .kind(myco_napplet_runtime::KIND_ROOT)
            .build();
        let named = NappletBuilder::new()
            .keys(keys.clone())
            .d_tag(Some("installed"))
            .build();
        relay.publish(root.manifest).await.unwrap();
        relay.publish(named.manifest).await.unwrap();
        for _ in 0..12 {
            relay
                .publish(NappletBuilder::new().build().manifest)
                .await
                .unwrap();
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let held = HeldNapplets {
            relay: relay.clone(),
            blobs: Arc::new(MemBlobs::new()),
            installed: Arc::new({
                let calls = calls.clone();
                move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    vec![
                        (keys.public_key(), None),
                        (keys.public_key(), Some("installed".into())),
                    ]
                }
            }),
        };
        assert!(!held.has_file("not-named").await);
        assert_eq!(
            relay.returned.load(Ordering::SeqCst),
            2,
            "unrelated authors must not be materialized for blob authorization"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let queries = relay.queries.lock().unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].len(), 1);
        assert_eq!(
            queries[0][0],
            Filter::new().kinds(napplet_kinds()).author(root.author)
        );
    }
}
