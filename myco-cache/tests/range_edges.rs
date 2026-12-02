use myco_cache::BlobCache;
use nsite_deck::seams::BlobStore;

#[tokio::test]
async fn out_of_bounds_range_does_not_evict_an_existing_blob() {
    let cache = BlobCache::scratch(8_000);
    let hash = cache.put(b"0123456789").await.unwrap();
    assert_eq!(cache.get_range(&hash, 9, 2).await.unwrap(), None);
    assert_eq!(
        cache.get(&hash).await.unwrap(),
        Some(b"0123456789".to_vec())
    );
}
