#[path = "neighbors.rs"]
pub mod neighbor;

#[cfg(test)]
mod tests {
    use crate::neighbor::{
        extensions::NSITE_UPDATES,
        updates::sources::{ExtensionSource, NeighborhoodSource},
        Call, Neighbors, Record,
    };
    use nsite_deck::PeerSource;
    use sha2::{Digest, Sha256};
    use std::sync::{Arc, Weak};

    const A: u8 = 1;
    const B: u8 = 2;
    const BYTES: &[u8] = b"valid content shared between neighborhood scopes";
    fn hash() -> String {
        hex::encode(Sha256::digest(BYTES))
    }
    fn fixture(records: Vec<Record>) -> Arc<Neighbors> {
        Arc::new(Neighbors::new(records))
    }
    fn source(n: &Arc<Neighbors>) -> ExtensionSource {
        ExtensionSource {
            neighbors: Arc::downgrade(n),
            extension: NSITE_UPDATES,
        }
    }
    fn put(n: &Neighbors, remote: bool, id: u8) {
        let mut state = n.state.lock().unwrap();
        let store = if remote {
            &mut state.remote
        } else {
            &mut state.local
        };
        store.insert((id, hash()), BYTES.to_vec());
    }
    fn calls(n: &Neighbors) -> Vec<Call> {
        n.state.lock().unwrap().calls.clone()
    }
    async fn fetch(s: &impl PeerSource) -> Option<Vec<u8>> {
        // Public servers are deliberately irrelevant to these production sources.
        s.fetch_blob(&hash(), &["https://unused.invalid".into()])
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn later_local_scope_prevents_remote_fetch_and_incidental_write() {
        let n = fixture(vec![Record::eligible(A), Record::eligible(B)]);
        put(&n, true, A);
        put(&n, false, B);
        assert_eq!(fetch(&source(&n)).await, Some(BYTES.to_vec()));
        let state = n.state.lock().unwrap();
        let remote_calls = state
            .calls
            .iter()
            .filter(|c| matches!(c, Call::Remote(_)))
            .count();
        eprintln!(
            "routing trace: {:?}; A now contains blob: {}",
            state.calls,
            state.local.contains_key(&(A, hash()))
        );
        assert_eq!(
            remote_calls, 0,
            "all eligible local scopes must precede any remote fetch"
        );
        assert!(
            !state.local.contains_key(&(A, hash())),
            "a local hit in B must not incidentally populate A"
        );
        assert!(!state.calls.iter().any(|c| matches!(c, Call::Write(_))));
    }

    #[tokio::test]
    async fn denied_gets_skips_both_local_and_remote() {
        let mut denied = Record::eligible(A);
        denied.policy.get = false;
        let n = fixture(vec![denied, Record::eligible(B)]);
        put(&n, false, A);
        put(&n, true, A);
        put(&n, false, B);
        assert_eq!(fetch(&source(&n)).await, Some(BYTES.to_vec()));
        assert_eq!(calls(&n), vec![Call::Records, Call::Local(B)]);
    }

    #[tokio::test]
    async fn blob_read_denial_does_not_expose_local_bytes() {
        let mut denied = Record::eligible(A);
        denied.blob_read = false;
        let n = fixture(vec![denied]);
        put(&n, false, A);
        assert_eq!(fetch(&source(&n)).await, None);
        assert_eq!(
            calls(&n),
            vec![Call::Records, Call::Local(A), Call::Remote(A)]
        );
    }

    #[tokio::test]
    async fn no_local_bytes_falls_back_to_remote_and_keeps_valid_blob() {
        let n = fixture(vec![Record::eligible(A)]);
        put(&n, true, A);
        assert_eq!(fetch(&source(&n)).await, Some(BYTES.to_vec()));
        assert_eq!(
            calls(&n),
            vec![
                Call::Records,
                Call::Local(A),
                Call::Remote(A),
                Call::Write(A)
            ]
        );
        assert_eq!(
            n.state.lock().unwrap().local.get(&(A, hash())),
            Some(&BYTES.to_vec())
        );
    }

    #[tokio::test]
    async fn missing_weak_returns_none() {
        let s = ExtensionSource {
            neighbors: Weak::new(),
            extension: NSITE_UPDATES,
        };
        assert_eq!(fetch(&s).await, None);
    }

    #[tokio::test]
    async fn no_source_has_bytes_returns_none() {
        let n = fixture(vec![Record::eligible(A), Record::eligible(B)]);
        assert_eq!(fetch(&source(&n)).await, None);
        let trace = calls(&n);
        assert_eq!(
            trace
                .iter()
                .filter_map(|c| if let Call::Local(id) = c {
                    Some(*id)
                } else {
                    None
                })
                .collect::<Vec<_>>(),
            vec![A, B]
        );
        assert_eq!(
            trace
                .iter()
                .filter_map(|c| if let Call::Remote(id) = c {
                    Some(*id)
                } else {
                    None
                })
                .collect::<Vec<_>>(),
            vec![A, B]
        );
        assert_eq!(
            trace.iter().filter(|c| matches!(c, Call::Records)).count(),
            1
        );
    }

    #[tokio::test]
    async fn first_local_hit_retains_record_order() {
        let n = fixture(vec![Record::eligible(B), Record::eligible(A)]);
        put(&n, false, A);
        put(&n, false, B);
        assert_eq!(fetch(&source(&n)).await, Some(BYTES.to_vec()));
        assert_eq!(calls(&n), vec![Call::Records, Call::Local(B)]);
    }

    #[tokio::test]
    async fn neighborhood_source_stays_scoped_even_when_other_scope_has_local_bytes() {
        let n = fixture(vec![Record::eligible(A), Record::eligible(B)]);
        put(&n, false, B);
        put(&n, true, A);
        let s = NeighborhoodSource {
            neighbors: n.clone(),
            n: A,
        };
        assert_eq!(fetch(&s).await, Some(BYTES.to_vec()));
        assert_eq!(
            calls(&n),
            vec![Call::Local(A), Call::Remote(A), Call::Write(A)]
        );
    }
}
