use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt as _, Shared};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

include!(concat!(env!("OUT_DIR"), "/production.rs"));

mod seams {
    pub use super::{HttpsError, HttpsErrorCode, HttpsFetcher};
}

// Only the HTTP transport is replaced: deterministic, explicitly released,
// and counted. Flight ownership, get(), policy gates, cleanup and seam are real.
struct Inner {
    offline_only: Gate,
    internet_down: Gate,
    hits: AtomicUsize,
    release: tokio::sync::Semaphore,
}

impl Inner {
    async fn fetch(&self, _url: String, max_bytes: usize) -> Result<Vec<u8>, HttpsError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        self.release.acquire().await.unwrap().forget();
        if max_bytes < 8192 {
            return Err(HttpsError::new(
                HttpsErrorCode::TooLarge,
                "test body exceeds cap",
            ));
        }
        Ok(vec![42; 8192])
    }
}

#[cfg(test)]
mod account_picture;

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{future::join_all, poll};
    use std::sync::atomic::AtomicBool;
    use std::{pin::pin, task::Poll, time::Duration};

    fn setup() -> (NappletHttps, Arc<AtomicBool>, Arc<AtomicBool>) {
        let offline = Arc::new(AtomicBool::new(false));
        let down = Arc::new(AtomicBool::new(false));
        let (o, d) = (offline.clone(), down.clone());
        (
            NappletHttps {
                inner: Arc::new(Inner {
                    offline_only: Arc::new(move || o.load(Ordering::SeqCst)),
                    internet_down: Arc::new(move || d.load(Ordering::SeqCst)),
                    hits: AtomicUsize::new(0),
                    release: tokio::sync::Semaphore::new(0),
                }),
                flights: Arc::default(),
            },
            offline,
            down,
        )
    }

    #[tokio::test]
    async fn runtime_test_fetcher_keeps_bytes_caps_and_errors() {
        let memory = MemHttps::default();
        let fetcher: &dyn HttpsFetcher = &memory;
        memory.serve("https://example.test/body", b"hello");
        assert_eq!(
            fetcher
                .get("https://example.test/body", 5)
                .await
                .unwrap()
                .as_slice(),
            b"hello"
        );
        assert_eq!(
            fetcher
                .get("https://example.test/body", 4)
                .await
                .unwrap_err()
                .code,
            HttpsErrorCode::TooLarge
        );
        memory.fail("https://example.test/body", HttpsErrorCode::Timeout);
        assert_eq!(
            fetcher
                .get("https://example.test/body", 5)
                .await
                .unwrap_err()
                .code,
            HttpsErrorCode::Timeout
        );
        assert_eq!(
            fetcher
                .get("https://example.test/missing", 5)
                .await
                .unwrap_err()
                .code,
            HttpsErrorCode::NotFound
        );
        assert_eq!(memory.asked().len(), 4);
    }

    async fn settled(https: &NappletHttps) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !https.flights.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("driver did not clear flights");
    }

    #[tokio::test]
    async fn overlapping_callers_share_one_body_allocation() {
        let (https, _, _) = setup();
        // Go through the production object-safe seam, not just an inherent method.
        let fetcher: &dyn HttpsFetcher = &https;
        let mut calls: Vec<_> = (0..8)
            .map(|_| fetcher.get("https://example.test/body", 8192))
            .collect();
        for call in &mut calls {
            assert!(matches!(poll!(call.as_mut()), Poll::Pending));
        }
        assert_eq!(https.inner.hits.load(Ordering::SeqCst), 1);
        https.inner.release.add_permits(1);
        let bodies: Vec<_> = join_all(calls)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        for body in &bodies {
            assert_eq!(body.as_slice(), &[42; 8192]);
            assert_eq!(
                body.as_ptr(),
                bodies[0].as_ptr(),
                "overlapping HTTPS callers must retain the same body allocation"
            );
        }
        settled(&https).await;
        assert_eq!(https.inner.hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            bodies[0].as_slice(),
            &[42; 8192],
            "cleanup must not invalidate callers' bodies"
        );
    }

    #[tokio::test]
    async fn policy_gates_are_checked_before_joining_a_flight() {
        let (https, offline, down) = setup();
        let mut first = pin!(https.get("https://example.test/body", 8192));
        assert!(poll!(&mut first).is_pending());
        offline.store(true, Ordering::SeqCst);
        assert_eq!(
            https
                .get("https://example.test/body", 8192)
                .await
                .unwrap_err()
                .code,
            HttpsErrorCode::BlockedByPolicy
        );
        offline.store(false, Ordering::SeqCst);
        down.store(true, Ordering::SeqCst);
        assert_eq!(
            https
                .get("https://example.test/body", 8192)
                .await
                .unwrap_err()
                .code,
            HttpsErrorCode::NetworkError
        );
        assert_eq!(https.inner.hits.load(Ordering::SeqCst), 1);
        https.inner.release.add_permits(1);
        first.await.unwrap();
        settled(&https).await;
        assert_eq!(
            NoHttps
                .get("https://example.test/body", 8192)
                .await
                .unwrap_err()
                .code,
            HttpsErrorCode::BlockedByPolicy
        );
    }

    #[tokio::test]
    async fn cancelled_asker_does_not_strand_the_driver() {
        let (https, _, _) = setup();
        let mut call = https.get("https://example.test/body", 8192);
        assert!(poll!(call.as_mut()).is_pending());
        drop(call);
        https.inner.release.add_permits(1);
        settled(&https).await;
        let mut next = https.get("https://example.test/body", 8192);
        assert!(poll!(next.as_mut()).is_pending());
        assert_eq!(https.inner.hits.load(Ordering::SeqCst), 2);
        https.inner.release.add_permits(1);
        next.await.unwrap();
        settled(&https).await;
    }

    #[tokio::test]
    async fn url_and_cap_keys_stay_separate_and_errors_are_shared() {
        let (https, _, _) = setup();
        let mut a = https.get("https://example.test/a", 8192);
        let mut b = https.get("https://example.test/b", 8192);
        let mut small = https.get("https://example.test/a", 8191);
        let mut small_peer = https.get("https://example.test/a", 8191);
        assert!(poll!(a.as_mut()).is_pending());
        assert!(poll!(b.as_mut()).is_pending());
        assert!(poll!(small.as_mut()).is_pending());
        assert!(poll!(small_peer.as_mut()).is_pending());
        assert_eq!(https.inner.hits.load(Ordering::SeqCst), 3);
        https.inner.release.add_permits(3);
        assert_eq!(a.await.unwrap().len(), 8192);
        assert_eq!(b.await.unwrap().len(), 8192);
        let error = small.await.unwrap_err();
        assert_eq!(error.code, HttpsErrorCode::TooLarge);
        assert_eq!(small_peer.await.unwrap_err(), error);
        settled(&https).await;
    }
}
