use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use nostr::{Event, EventBuilder, Keys, Kind, PublicKey, Tag};
use nsite_deck::model::Manifest;
use nsite_deck::seams::{BlobStore, PeerSource};
use nsite_deck::sync::{sha256_hex, stage_blobs, sync_site, SyncOutcome};
use nsite_deck::testing::{build_test_site, MemBlobs, MemRelay};

struct Source {
    replies: Mutex<VecDeque<anyhow::Result<Option<Vec<u8>>>>>,
    calls: Mutex<Vec<(String, Vec<String>)>>,
    event: Event,
}
#[async_trait]
impl PeerSource for Source {
    async fn fetch_manifest(
        &self,
        _: &PublicKey,
        _: Option<&str>,
    ) -> anyhow::Result<Option<Event>> {
        Ok(Some(self.event.clone()))
    }
    async fn fetch_blob(&self, hash: &str, servers: &[String]) -> anyhow::Result<Option<Vec<u8>>> {
        self.calls
            .lock()
            .unwrap()
            .push((hash.to_owned(), servers.to_vec()));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected fetch")
    }
    async fn author_servers(&self, _: &PublicKey) -> Vec<String> {
        vec!["https://first".into(), "https://second".into()]
    }
}

#[tokio::test]
async fn staging_preserves_priority_path_order_dedup_cache_and_progress() {
    let site = build_test_site(
        &[
            ("/a", b"rest-a"),
            ("/z", b"rest-z"),
            ("/favicon.ico", b"ico"),
            ("/favicon.png", b"png"),
            ("/apple-touch-icon.png", b"apple"),
            ("/index.html", b"index"),
            ("/alias", b"ico"),
            ("/favicon-alias", b"png"),
        ],
        None,
        None,
    );
    let mut manifest = Manifest::from_event(site.manifest.clone()).unwrap();
    manifest.servers = vec!["https://first".into()];
    let source = Source {
        event: site.manifest,
        replies: Mutex::new(
            [b"ico".as_slice(), b"apple", b"index", b"rest-a", b"rest-z"]
                .into_iter()
                .map(|bytes| Ok(Some(bytes.to_vec())))
                .collect(),
        ),
        calls: Mutex::new(Vec::new()),
    };
    let blobs = MemBlobs::new();
    blobs.put(b"png").await.unwrap();
    let progress = Mutex::new(Vec::new());
    assert_eq!(
        stage_blobs(&blobs, &source, &manifest, &|p, t| progress
            .lock()
            .unwrap()
            .push((p, t)))
        .await
        .unwrap(),
        SyncOutcome::Ready
    );
    assert_eq!(
        *progress.lock().unwrap(),
        (0..=6).map(|p| (p, 6)).collect::<Vec<_>>()
    );
    let calls = source.calls.lock().unwrap().clone();
    let expected: Vec<_> = [b"ico".as_slice(), b"apple", b"index", b"rest-a", b"rest-z"]
        .into_iter()
        .map(sha256_hex)
        .collect();
    assert_eq!(
        calls
            .iter()
            .map(|(hash, _)| hash.clone())
            .collect::<Vec<_>>(),
        expected
    );
    assert!(calls
        .iter()
        .all(|(_, servers)| servers == &["https://first", "https://second"]));
    for hash in manifest.blob_hashes() {
        assert!(blobs.has(hash).await);
    }
}

#[tokio::test]
async fn staging_retries_missing_corruption_and_transport_error_then_stores_verified_bytes() {
    let site = build_test_site(
        &[("/index.html", b"valid"), ("/alias", b"valid")],
        None,
        None,
    );
    let manifest = Manifest::from_event(site.manifest.clone()).unwrap();
    let source = Source {
        event: site.manifest,
        replies: Mutex::new(VecDeque::from([
            Ok(None),
            Ok(Some(b"corrupt".to_vec())),
            Err(anyhow::anyhow!("link dropped")),
            Ok(Some(b"valid".to_vec())),
        ])),
        calls: Mutex::new(Vec::new()),
    };
    let blobs = MemBlobs::new();
    let progress = Mutex::new(Vec::new());
    assert_eq!(
        stage_blobs(&blobs, &source, &manifest, &|p, t| progress
            .lock()
            .unwrap()
            .push((p, t)))
        .await
        .unwrap(),
        SyncOutcome::Ready
    );
    assert_eq!(source.calls.lock().unwrap().len(), 4);
    assert_eq!(*progress.lock().unwrap(), vec![(0, 1), (1, 1)]);
    assert_eq!(
        blobs.get(&sha256_hex(b"valid")).await.unwrap(),
        Some(b"valid".to_vec())
    );
    assert!(!blobs.has(&sha256_hex(b"corrupt")).await);
}

#[tokio::test]
async fn exhausted_missing_or_corrupt_blob_aborts_with_unique_totals_without_activation() {
    for corrupt in [false, true] {
        let site = build_test_site(
            &[
                ("/favicon.ico", b"cached"),
                ("/index.html", b"missing"),
                ("/alias", b"missing"),
                ("/z", b"later"),
            ],
            None,
            None,
        );
        let source = Source {
            event: site.manifest,
            replies: Mutex::new(
                (0..4)
                    .map(|_| Ok(corrupt.then(|| b"wrong".to_vec())))
                    .collect(),
            ),
            calls: Mutex::new(Vec::new()),
        };
        let blobs = MemBlobs::new();
        blobs.put(b"cached").await.unwrap();
        let relay = MemRelay::new();
        let progress = Mutex::new(Vec::new());
        let addr = nsite_deck::host::SiteAddr {
            author: site.author,
            d_tag: None,
        };
        assert_eq!(
            sync_site(&relay, &blobs, &source, &addr, &|p, t| progress
                .lock()
                .unwrap()
                .push((p, t)))
            .await
            .unwrap(),
            SyncOutcome::Incomplete {
                present: 1,
                total: 3
            }
        );
        assert_eq!(*progress.lock().unwrap(), vec![(0, 3), (1, 3)]);
        let calls = source.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 4);
        assert!(calls
            .iter()
            .all(|(hash, _)| hash == &sha256_hex(b"missing")));
        assert!(relay.is_empty());
        assert!(!blobs.has(&sha256_hex(b"wrong")).await);
        assert!(!blobs.has(&sha256_hex(b"later")).await);
    }
}

#[tokio::test]
async fn empty_manifest_reports_zero_and_is_ready() {
    let site = build_test_site(&[], None, None);
    let manifest = Manifest::from_event(site.manifest.clone()).unwrap();
    let source = Source {
        event: site.manifest,
        replies: Mutex::new(VecDeque::new()),
        calls: Mutex::new(Vec::new()),
    };
    let progress = Mutex::new(Vec::new());
    assert_eq!(
        stage_blobs(&MemBlobs::new(), &source, &manifest, &|p, t| progress
            .lock()
            .unwrap()
            .push((p, t)))
        .await
        .unwrap(),
        SyncOutcome::Ready
    );
    assert_eq!(*progress.lock().unwrap(), vec![(0, 0)]);
    assert!(source.calls.lock().unwrap().is_empty());
}

#[test]
fn a_path_whose_hash_is_not_a_sha256_is_dropped() {
    let sha = "ab".repeat(32);
    let event = EventBuilder::new(Kind::from(15128), "")
        .tags([
            Tag::parse(["path", "/index.html", &sha]).unwrap(),
            Tag::parse(["path", "/k.txt", "../user.nsec"]).unwrap(),
        ])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let manifest = Manifest::from_event(event).unwrap();
    assert_eq!(manifest.hash_for("/index.html"), Some(sha.as_str()));
    assert_eq!(manifest.hash_for("/k.txt"), None);
}
