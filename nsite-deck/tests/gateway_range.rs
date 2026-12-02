use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use nsite_deck::seams::{BlobStore, RelayBackend};
use nsite_deck::testing::{build_test_site, MemRelay};

struct Counted {
    bytes: Vec<u8>,
    full_reads: AtomicUsize,
    range_reads: AtomicUsize,
    range_bytes: AtomicUsize,
}

#[async_trait]
impl BlobStore for Counted {
    async fn has(&self, _: &str) -> bool {
        true
    }
    async fn size(&self, _: &str) -> anyhow::Result<Option<u64>> {
        Ok(Some(self.bytes.len() as u64))
    }
    async fn get(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.full_reads.fetch_add(1, Ordering::SeqCst);
        Ok(Some(self.bytes.clone()))
    }
    async fn get_range(
        &self,
        _: &str,
        offset: u64,
        length: u64,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        self.range_reads.fetch_add(1, Ordering::SeqCst);
        self.range_bytes
            .fetch_add(length as usize, Ordering::SeqCst);
        Ok(Some(
            self.bytes[offset as usize..(offset + length) as usize].to_vec(),
        ))
    }
    async fn put(&self, _: &[u8]) -> anyhow::Result<String> {
        unreachable!()
    }
    async fn wipe(&self) -> anyhow::Result<()> {
        unreachable!()
    }
}

async fn request(
    bytes: &[u8],
    range: Option<&str>,
) -> (nsite_deck::gateway::GatewayResponse, Counted) {
    let site = build_test_site(&[("/movie.mp4", bytes)], None, None);
    let relay = MemRelay::default();
    relay.publish(site.manifest).await.unwrap();
    let store = Counted {
        bytes: bytes.to_vec(),
        full_reads: AtomicUsize::new(0),
        range_reads: AtomicUsize::new(0),
        range_bytes: AtomicUsize::new(0),
    };
    let host = format!(
        "{}.nsite",
        nsite_deck::host::SiteAddr {
            author: site.author,
            d_tag: None
        }
        .host_label()
    );
    let response = nsite_deck::gateway::serve(&relay, &store, &host, "/movie.mp4", range).await;
    (response, store)
}

#[tokio::test]
async fn small_range_does_not_read_the_full_body() {
    let (response, store) = request(&vec![7; 1_000_000], Some("bytes=100-109")).await;
    assert_eq!(response.status, 206);
    assert_eq!(response.body, vec![7; 10]);
    assert_eq!(store.range_reads.load(Ordering::SeqCst), 1);
    assert_eq!(store.range_bytes.load(Ordering::SeqCst), 10);
    assert!(response
        .headers
        .contains(&("Content-Range".into(), "bytes 100-109/1000000".into())));
    assert_eq!(
        store.full_reads.load(Ordering::SeqCst),
        0,
        "a small range must use bounded storage I/O"
    );
}

#[tokio::test]
async fn invalid_range_does_not_read_the_body() {
    let (response, store) = request(b"0123456789", Some("bytes=20-30")).await;
    assert_eq!(response.status, 416);
    assert_eq!(store.range_reads.load(Ordering::SeqCst), 0);
    assert!(response.body.is_empty());
    assert_eq!(
        response.headers,
        vec![("Content-Range".into(), "bytes */10".into())]
    );
    assert_eq!(
        store.full_reads.load(Ordering::SeqCst),
        0,
        "an invalid range must be rejected from metadata alone"
    );
}
