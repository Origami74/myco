#![cfg(test)]

#[path = "../../src/keep_seen.rs"]
mod keep_seen;

mod tiered {
    use nostr::Event;
    include!(concat!(env!("OUT_DIR"), "/private.rs"));
}

mod allocations {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        static MAX: Cell<Option<usize>> = const { Cell::new(None) };
    }

    fn record(bytes: usize) {
        let _ = MAX.try_with(|max| {
            if let Some(previous) = max.get() {
                max.set(Some(previous.max(bytes)));
            }
        });
    }

    struct Measured;
    // SAFETY: every operation delegates unchanged to the system allocator;
    // thread-local accounting neither allocates nor accesses allocated memory.
    unsafe impl GlobalAlloc for Measured {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            record(size);
            unsafe { System.realloc(ptr, layout, size) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Measured = Measured;

    pub fn largest(f: impl FnOnce()) -> usize {
        MAX.with(|max| max.set(Some(0)));
        f();
        MAX.with(|max| max.replace(None).unwrap())
    }
}

mod content {
    include!(concat!(env!("OUT_DIR"), "/content.rs"));

    fn scratch(keep: bool) -> Content {
        Content {
            event_cache: Arc::new(myco_cache::EventCache::scratch(16 * 1024 * 1024)),
            keep_seen: keep.then(|| {
                crate::keep_seen::KeepSeen::new(Arc::new(myco_relay::RelayStore::in_memory()))
            }),
            remembering: Arc::new(tokio::sync::Semaphore::new(REMEMBER_IN_FLIGHT)),
        }
    }

    fn event(kind: u16, content: &str) -> Event {
        nostr::EventBuilder::new(nostr::Kind::from(kind), content)
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap()
    }

    #[test]
    fn remember_without_a_runtime_does_not_clone_payloads() {
        let content = scratch(false);
        let note = event(1, &"x".repeat(32 * 1024));
        let largest = crate::allocations::largest(|| {
            assert!(content.remember([&note]).is_none());
        });
        assert!(
            largest < note.content.len(),
            "no-runtime cache offer allocated {largest} bytes"
        );
        assert_eq!(content.remembering.available_permits(), REMEMBER_IN_FLIGHT);
        assert_eq!(content.event_cache.stats().count, 0);
    }

    #[tokio::test]
    async fn empty_and_private_batches_release_admission() {
        let content = scratch(false);
        let private = event(1059, "private");
        for _ in 0..REMEMBER_IN_FLIGHT + 1 {
            assert!(content.remember([]).is_none());
            assert!(content.remember([&private]).is_none());
            assert_eq!(content.remembering.available_permits(), REMEMBER_IN_FLIGHT);
        }
        let note = event(1, "accepted afterwards");
        content.remember([&note]).unwrap().await.unwrap();
        assert!(content.event_cache.contains(&note.id.to_bytes()));
        assert_eq!(content.remembering.available_permits(), REMEMBER_IN_FLIGHT);
    }

    #[tokio::test]
    async fn accepted_remember_preserves_filtering_and_batch_limit() {
        let content = scratch(true);
        let mut events: Vec<Event> = [4, 13, 14, 1059, 1060]
            .into_iter()
            .map(|kind| event(kind, "private"))
            .collect();
        events.push(event(0, "{}"));
        let notes: Vec<Event> = (0..REMEMBER_PER_BATCH + 2)
            .map(|i| event(1, &format!("note {i}")))
            .collect();
        let input = events.iter().chain(notes.iter());
        content.remember(input).unwrap().await.unwrap();
        assert_eq!(content.event_cache.stats().count, REMEMBER_PER_BATCH as u64);
        for event in &events {
            assert!(!content.event_cache.contains(&event.id.to_bytes()));
        }
        for (i, note) in notes.iter().enumerate() {
            assert_eq!(
                content.event_cache.contains(&note.id.to_bytes()),
                i < REMEMBER_PER_BATCH
            );
        }
        assert_eq!(content.remembering.available_permits(), REMEMBER_IN_FLIGHT);
    }

    #[tokio::test]
    async fn with_no_keep_tap_kept_kinds_still_go_to_the_cache() {
        let content = scratch(false);
        let profile = event(0, "{}");
        let private = event(4, "private");
        content
            .remember([&private, &profile])
            .unwrap()
            .await
            .unwrap();
        assert_eq!(content.event_cache.stats().count, 1);
        assert!(content.event_cache.contains(&profile.id.to_bytes()));
    }

    #[tokio::test]
    async fn a_saturated_cache_does_not_suppress_the_keep_seen_tap() {
        use nsite_deck::seams::RelayBackend;
        let store = Arc::new(myco_relay::RelayStore::in_memory());
        let mut content = scratch(false);
        content.keep_seen = Some(crate::keep_seen::KeepSeen::new(store.clone()));
        let _held = content
            .remembering
            .clone()
            .try_acquire_many_owned(REMEMBER_IN_FLIGHT as u32)
            .unwrap();
        let profile = event(0, "{}");
        let note = event(1, "not cached");
        assert!(content.remember([&profile, &note]).is_none());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let kept = store
                    .query(&[nostr::Filter::new().id(profile.id)])
                    .await
                    .unwrap();
                if !kept.is_empty() {
                    assert_eq!(kept[0].id, profile.id);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("independent keep-seen write completed");
        assert_eq!(content.event_cache.stats().count, 0);
    }

    #[tokio::test]
    async fn busy_remember_does_not_clone_payloads() {
        let content = scratch(false);
        let _held = content
            .remembering
            .clone()
            .try_acquire_many_owned(REMEMBER_IN_FLIGHT as u32)
            .unwrap();
        let note = event(1, &"x".repeat(32 * 1024));
        let input = [&note];
        // The initial Vec<&Event> is intentional. A payload-sized allocation
        // here, unlike that small reference vector, reveals a rejected clone.
        let largest = crate::allocations::largest(|| {
            assert!(content.remember(input.iter().copied()).is_none());
        });
        assert!(
            largest < note.content.len(),
            "rejected cache offer allocated {largest} bytes (payload clone)"
        );
        assert_eq!(content.event_cache.stats().count, 0);
    }
}
