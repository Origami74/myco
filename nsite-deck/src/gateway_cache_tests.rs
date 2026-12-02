use super::*;
use crate::testing::build_test_site;
use nostr::{EventBuilder, Keys, Kind, Tag};

#[tokio::test]
async fn serving_populates_and_reuses_the_instance_cache() {
    use crate::testing::{MemBlobs, MemRelay};
    let site = build_test_site(&[("/index.html", b"hello")], None, None);
    let addr = SiteAddr {
        author: site.author,
        d_tag: None,
    };
    let host = format!("{}.nsite", addr.host_label());
    let relay = MemRelay::new();
    let blobs = MemBlobs::new();
    relay.publish(site.manifest.clone()).await.unwrap();
    blobs.put(b"hello").await.unwrap();
    let cache = ManifestCache::default();
    assert_eq!(
        serve_cached(&relay, &blobs, &host, "/", None, &cache)
            .await
            .status,
        200
    );
    let first = cache
        .entries
        .lock()
        .unwrap()
        .get(&site.manifest.id)
        .cloned();
    assert!(
        first.is_some(),
        "gateway must use the supplied instance cache"
    );
    assert_eq!(
        serve_cached(&relay, &blobs, &host, "/", Some("bytes=1-3"), &cache)
            .await
            .body,
        b"ell"
    );
    let second = cache
        .entries
        .lock()
        .unwrap()
        .get(&site.manifest.id)
        .cloned()
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&first.unwrap(), &second));
}

#[test]
fn oversized_string_payload_is_not_retained() {
    let cache = ManifestCache::default();
    let event = EventBuilder::new(Kind::from(15128), "x".repeat(65537))
        .sign_with_keys(&Keys::generate())
        .unwrap();
    cache.parse(event.clone()).unwrap();
    cache.parse(event).unwrap();
    assert!(
        cache.entries.lock().unwrap().is_empty(),
        "oversized strings must bypass retention"
    );
}

#[test]
fn excessive_tag_structure_is_not_retained() {
    for tags in [
        vec![Tag::parse(["z"]).unwrap(); 1025],
        vec![Tag::parse(vec![""; 4097]).unwrap()],
    ] {
        let cache = ManifestCache::default();
        let event = EventBuilder::new(Kind::from(15128), "")
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .unwrap();
        cache.parse(event).unwrap();
        assert!(
            cache.entries.lock().unwrap().is_empty(),
            "tag structure must be bounded independently of string bytes"
        );
    }
}

#[test]
fn parse_errors_are_not_retained() {
    let cache = ManifestCache::default();
    let invalid = EventBuilder::new(Kind::from(35128), "")
        .sign_with_keys(&Keys::generate())
        .unwrap();
    for _ in 0..2 {
        assert!(
            cache.parse(invalid.clone()).is_err(),
            "named sites require a d tag"
        );
        assert!(cache.entries.lock().unwrap().is_empty());
    }
}

#[test]
fn independent_gateways_do_not_share_cached_manifests() {
    let event = build_test_site(&[], None, None).manifest;
    let first_cache = ManifestCache::default();
    let second_cache = ManifestCache::default();
    let first = first_cache.parse(event.clone()).unwrap();
    let second = second_cache.parse(event).unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
}

#[test]
fn retained_manifest_count_is_bounded() {
    let cache = ManifestCache::default();
    for _ in 0..40 {
        cache
            .parse(build_test_site(&[], None, None).manifest)
            .unwrap();
    }
    assert!(
        cache.entries.lock().unwrap().len() <= 32,
        "cache must retain at most 32 manifests"
    );
}
