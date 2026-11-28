use async_trait::async_trait;
use nostr::{Event, Filter, Keys};
use nsite_deck::gateway::{readiness_cached, serve_cached, ManifestCache, SharedReadiness};
use nsite_deck::seams::{BlobStore, RelayBackend};
use nsite_deck::testing::{build_test_site, build_test_site_with_keys, MemBlobs, MemRelay};
use nsite_deck::SiteAddr;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn readiness_reuses_the_parsed_manifest_allocation() {
    let site = build_test_site(&[("/index.html", b"hello")], None, None);
    let addr = SiteAddr {
        author: site.author,
        d_tag: None,
    };
    let relay = MemRelay::new();
    let blobs = MemBlobs::new();
    relay.publish(site.manifest).await.unwrap();
    for (_, bytes) in site.blobs {
        blobs.put(&bytes).await.unwrap();
    }
    let cache = ManifestCache::default();
    let SharedReadiness::Ready(first) = readiness_cached(&relay, &blobs, &addr, &cache)
        .await
        .unwrap()
    else {
        panic!("not ready")
    };
    let SharedReadiness::Ready(second) = readiness_cached(&relay, &blobs, &addr, &cache)
        .await
        .unwrap()
    else {
        panic!("not ready")
    };
    assert!(
        Arc::ptr_eq(&first, &second),
        "readiness must reuse parsing, not clone the manifest"
    );
}

// One selected slot, controlled explicitly to model backend replacement/removal.
#[derive(Default)]
struct SelectedSlot(Mutex<Option<Event>>);
#[async_trait]
impl RelayBackend for SelectedSlot {
    async fn publish(&self, event: Event) -> anyhow::Result<()> {
        event.verify()?;
        *self.0.lock().unwrap() = Some(event);
        Ok(())
    }
    async fn query(&self, _: &[Filter]) -> anyhow::Result<Vec<Event>> {
        Ok(self.0.lock().unwrap().iter().cloned().collect())
    }
}

#[tokio::test]
async fn newest_slot_selection_and_manifest_removal_are_live_on_every_request() {
    let keys = Keys::generate();
    let first = build_test_site_with_keys(&keys, &[("/index.html", b"old")], Some("app"), None);
    let second = build_test_site_with_keys(&keys, &[("/index.html", b"new")], Some("app"), None);
    let host = format!(
        "{}.nsite",
        SiteAddr {
            author: keys.public_key(),
            d_tag: Some("app".into())
        }
        .host_label()
    );
    let relay = SelectedSlot::default();
    let blobs = MemBlobs::new();
    blobs.put(b"old").await.unwrap();
    blobs.put(b"new").await.unwrap();
    let cache = ManifestCache::default();
    relay.publish(first.manifest).await.unwrap();
    assert_eq!(
        serve_cached(&relay, &blobs, &host, "/", None, &cache)
            .await
            .body,
        b"old"
    );
    relay.publish(second.manifest).await.unwrap();
    assert_eq!(
        serve_cached(&relay, &blobs, &host, "/", None, &cache)
            .await
            .body,
        b"new"
    );
    *relay.0.lock().unwrap() = None;
    assert_eq!(
        serve_cached(&relay, &blobs, &host, "/", None, &cache)
            .await
            .status,
        503
    );
}

#[tokio::test]
async fn eviction_of_an_unrequested_blob_immediately_returns_503() {
    let site = build_test_site(
        &[("/index.html", b"hello"), ("/other.js", b"other")],
        None,
        None,
    );
    let host = format!(
        "{}.nsite",
        SiteAddr {
            author: site.author,
            d_tag: None
        }
        .host_label()
    );
    let relay = MemRelay::new();
    let blobs = MemBlobs::new();
    relay.publish(site.manifest).await.unwrap();
    blobs.put(b"hello").await.unwrap();
    blobs.put(b"other").await.unwrap();
    let cache = ManifestCache::default();
    assert_eq!(
        serve_cached(&relay, &blobs, &host, "/", None, &cache)
            .await
            .status,
        200
    );
    blobs.wipe().await.unwrap();
    blobs.put(b"hello").await.unwrap();
    assert_eq!(
        serve_cached(&relay, &blobs, &host, "/", None, &cache)
            .await
            .status,
        503
    );
    blobs.put(b"other").await.unwrap();
    assert_eq!(
        serve_cached(&relay, &blobs, &host, "/", None, &cache)
            .await
            .status,
        200
    );
}
