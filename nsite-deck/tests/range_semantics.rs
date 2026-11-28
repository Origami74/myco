use async_trait::async_trait;
use nsite_deck::seams::{BlobStore, RelayBackend};
use nsite_deck::testing::{build_test_site, MemBlobs, MemRelay};

#[tokio::test]
async fn full_partial_empty_and_custom_404_semantics() {
    let relay = MemRelay::default();
    let blobs = MemBlobs::default();
    let site = build_test_site(
        &[
            ("/movie.mp4", b"0123456789"),
            ("/404.html", b"missing"),
            ("/empty.bin", b""),
        ],
        None,
        None,
    );
    for (_, bytes) in &site.blobs {
        blobs.put(bytes).await.unwrap();
    }
    relay.publish(site.manifest).await.unwrap();
    let host = format!(
        "{}.nsite",
        nsite_deck::host::SiteAddr {
            author: site.author,
            d_tag: None
        }
        .host_label()
    );
    for (path, range, status, body, cr) in [
        ("/movie.mp4", None, 200, &b"0123456789"[..], None),
        (
            "/movie.mp4",
            Some("bytes=3-"),
            206,
            &b"3456789"[..],
            Some("bytes 3-9/10"),
        ),
        (
            "/movie.mp4",
            Some("bytes=7-999"),
            206,
            &b"789"[..],
            Some("bytes 7-9/10"),
        ),
        (
            "/movie.mp4",
            Some("bytes=-3"),
            416,
            &b""[..],
            Some("bytes */10"),
        ),
        (
            "/movie.mp4",
            Some("bytes=1-2,4-5"),
            416,
            &b""[..],
            Some("bytes */10"),
        ),
        (
            "/movie.mp4",
            Some("bytes=9-1"),
            416,
            &b""[..],
            Some("bytes */10"),
        ),
        (
            "/movie.mp4",
            Some("bytes=18446744073709551616-"),
            416,
            &b""[..],
            Some("bytes */10"),
        ),
        (
            "/empty.bin",
            Some("bytes=0-"),
            416,
            &b""[..],
            Some("bytes */0"),
        ),
        ("/empty.bin", None, 200, &b""[..], None),
        ("/unknown", Some("bytes=1-2"), 404, &b"missing"[..], None),
    ] {
        let response = nsite_deck::gateway::serve(&relay, &blobs, &host, path, range).await;
        assert_eq!(
            (response.status, response.body.as_slice()),
            (status, body),
            "{path} {range:?}"
        );
        assert_eq!(
            response
                .headers
                .iter()
                .find(|(k, _)| k == "Content-Range")
                .map(|(_, v)| v.as_str()),
            cr
        );
        if status != 416 {
            assert!(response
                .headers
                .contains(&("Accept-Ranges".into(), "bytes".into())));
        }
    }
}

struct Vanished;
#[async_trait]
impl BlobStore for Vanished {
    async fn has(&self, _: &str) -> bool {
        true
    }
    async fn size(&self, _: &str) -> anyhow::Result<Option<u64>> {
        Ok(Some(10))
    }
    async fn get(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    async fn put(&self, _: &[u8]) -> anyhow::Result<String> {
        unreachable!()
    }
    async fn wipe(&self) -> anyhow::Result<()> {
        unreachable!()
    }
}
#[tokio::test]
async fn vanished_blob_after_metadata_is_not_a_partial_success() {
    let site = build_test_site(&[("/movie.mp4", b"0123456789")], None, None);
    let relay = MemRelay::default();
    relay.publish(site.manifest).await.unwrap();
    let host = format!(
        "{}.nsite",
        nsite_deck::host::SiteAddr {
            author: site.author,
            d_tag: None
        }
        .host_label()
    );
    let response =
        nsite_deck::gateway::serve(&relay, &Vanished, &host, "/movie.mp4", Some("bytes=2-4")).await;
    assert_eq!(response.status, 503);
}

#[tokio::test]
async fn existing_store_default_range_is_compatible_and_checked() {
    let blobs = MemBlobs::default();
    let hash = blobs.put(b"0123456789").await.unwrap();
    assert_eq!(
        blobs.get_range(&hash, 2, 3).await.unwrap(),
        Some(b"234".to_vec())
    );
    assert_eq!(blobs.get_range(&hash, 10, 0).await.unwrap(), Some(vec![]));
    assert_eq!(blobs.get_range(&hash, 9, 2).await.unwrap(), None);
    assert_eq!(blobs.get_range(&"a".repeat(64), 0, 1).await.unwrap(), None);
    assert!(blobs.get_range(&hash, u64::MAX, 2).await.is_err());
}
