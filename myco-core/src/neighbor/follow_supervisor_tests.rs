//! Storage and wire seams; lifecycle code is the actual production module.
mod data {
    pub fn start(links: std::sync::Arc<super::link::Links>) -> super::super::AbortOnDrop {
        let (tx, _rx) = tokio::sync::mpsc::channel(256);
        super::super::start(links, 1, vec![], tx, tokio::spawn(std::future::pending()))
    }
}
mod link {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };
    const REACHABLE_FOR: std::time::Duration = std::time::Duration::from_secs(120);
    impl Links {
        fn changed(&self) {
            self.changes.send_modify(|n| *n = n.wrapping_add(1));
        }
        pub fn mark_seen(&self, id: &str) {
            let back = self
                .seen
                .lock()
                .unwrap()
                .insert(id.into(), std::time::Instant::now())
                .is_none_or(|t| t.elapsed() >= REACHABLE_FOR);
            if back {
                self.changed();
            }
        }
    }
    impl super::super::Links for Links {
        type Link = Link;
        type Event = u8;
        type Filter = u8;
        type Neighborhood = u8;
        fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
            self.changes.subscribe()
        }
        fn carrying(&self, n: u8) -> Vec<Link> {
            self.carrying(n)
        }
        fn id(link: &Link) -> &str {
            &link.id
        }
        fn reachable(&self, id: &str) -> bool {
            self.seen
                .lock()
                .unwrap()
                .get(id)
                .is_some_and(|t| t.elapsed() < REACHABLE_FOR)
        }
        async fn follow(
            self: std::sync::Arc<Self>,
            link: Link,
            n: u8,
            filters: Vec<u8>,
            tx: tokio::sync::mpsc::Sender<u8>,
        ) {
            let _ = super::wire::follow(&link, n, &filters, tx, || self.mark_seen(&link.id)).await;
        }
    }
    #[derive(Clone)]
    pub struct Link {
        pub id: String,
        pub mode: Mode,
        pub attempts: std::sync::Arc<AtomicUsize>,
    }
    #[derive(Clone)]
    pub enum Mode {
        Pending,
        TrackPending(std::sync::Arc<AtomicUsize>),
        Fail,
        Panic,
        Recover(std::sync::Arc<tokio::sync::Notify>),
    }
    pub struct Links {
        pub carrying: Mutex<Vec<Link>>,
        pub seen: Mutex<std::collections::BTreeMap<String, std::time::Instant>>,
        pub scans: AtomicUsize,
        pub changes: tokio::sync::watch::Sender<u64>,
        pub after_scan: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl Links {
        pub fn new() -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                carrying: Mutex::new(vec![]),
                seen: Mutex::default(),
                scans: AtomicUsize::new(0),
                changes: tokio::sync::watch::channel(0).0,
                after_scan: Mutex::new(None),
            })
        }
        pub fn carrying(&self, _: u8) -> Vec<Link> {
            self.scans.fetch_add(1, Ordering::SeqCst);
            let snapshot = self.carrying.lock().unwrap().clone();
            if let Some(hook) = self.after_scan.lock().unwrap().take() {
                hook();
            }
            snapshot
        }
        pub fn notify(&self) {
            self.changed();
        }
        pub fn add(&self, mode: Mode) -> std::sync::Arc<AtomicUsize> {
            let attempts = std::sync::Arc::new(AtomicUsize::new(0));
            self.carrying.lock().unwrap().push(Link {
                id: "peer".into(),
                mode,
                attempts: attempts.clone(),
            });
            self.changed();
            attempts
        }
    }
}
mod wire {
    pub async fn follow(
        link: &super::link::Link,
        _: u8,
        _: &[u8],
        _: tokio::sync::mpsc::Sender<u8>,
        seen: impl FnOnce(),
    ) -> Result<(), &'static str> {
        use std::sync::atomic::Ordering;
        let attempt = link.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        match &link.mode {
            super::link::Mode::Pending => {
                seen();
                std::future::pending().await
            }
            super::link::Mode::TrackPending(active) => {
                struct Active<'a>(&'a std::sync::atomic::AtomicUsize);
                impl Drop for Active<'_> {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                active.fetch_add(1, Ordering::SeqCst);
                let _active = Active(active);
                seen();
                std::future::pending().await
            }
            super::link::Mode::Fail => Err("network failure"),
            super::link::Mode::Panic => panic!("simulated unexpected follow panic"),
            super::link::Mode::Recover(release) => match attempt {
                1 | 3 => Err("short failure"),
                2 => {
                    seen();
                    release.notified().await;
                    Ok(())
                }
                _ => {
                    seen();
                    std::future::pending().await
                }
            },
        }
    }
}
#[cfg(test)]
mod lifecycle {
    use super::*;
    use std::{sync::atomic::Ordering, time::Duration};
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }
    async fn await_attempts(attempts: &std::sync::atomic::AtomicUsize, expected: usize) {
        // A positive readiness condition, not an assumed number of turns.
        for _ in 0..1000 {
            if attempts.load(Ordering::SeqCst) == expected {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            expected,
            "follow readiness"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn held_completion_retries_immediately_then_resets_failure_backoff() {
        let links = link::Links::new();
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let attempts = links.add(link::Mode::Recover(release.clone()));
        links.mark_seen("peer");
        let _guard = data::start(links);
        await_attempts(&attempts, 1).await;
        settle().await;
        tokio::time::advance(Duration::from_millis(250)).await;
        await_attempts(&attempts, 2).await;
        // Production deliberately uses std::Instant. Advancing Tokio's clock
        // cannot cover the held branch; actually hold for the real threshold.
        std::thread::sleep(Duration::from_millis(15_010));
        release.notify_one();
        await_attempts(&attempts, 3).await;
        settle().await;
        tokio::time::advance(Duration::from_millis(249)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        tokio::time::advance(Duration::from_millis(1)).await;
        await_attempts(&attempts, 4).await;
    }

    #[tokio::test(start_paused = true)]
    async fn empty_supervisor_stays_parked_across_watchdog_periods() {
        let links = link::Links::new();
        let _guard = data::start(links.clone());
        settle().await;
        let baseline = links.scans.load(Ordering::SeqCst);
        assert_eq!(baseline, 1);
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(15)).await;
            settle().await;
        }
        assert_eq!(
            links.scans.load(Ordering::SeqCst),
            baseline,
            "empty supervisor woke solely for the periodic watchdog"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn unreachable_carrier_parks_then_mark_seen_wakes_it() {
        let links = link::Links::new();
        let attempts = links.add(link::Mode::Pending);
        let _guard = data::start(links.clone());
        settle().await;
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(15)).await;
            settle().await;
        }
        assert_eq!(links.scans.load(Ordering::SeqCst), 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        links.mark_seen("peer");
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
    #[tokio::test(start_paused = true)]
    async fn new_carrier_wakes_empty_supervisor_without_waiting_for_timer() {
        let links = link::Links::new();
        let _guard = data::start(links.clone());
        settle().await;
        links.mark_seen("peer");
        let attempts = links.add(link::Mode::Pending);
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
    #[tokio::test(start_paused = true)]
    async fn change_between_snapshot_and_wait_is_not_lost() {
        let links = link::Links::new();
        let weak = std::sync::Arc::downgrade(&links);
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = attempts.clone();
        *links.after_scan.lock().unwrap() = Some(Box::new(move || {
            let links = weak.upgrade().unwrap();
            links.carrying.lock().unwrap().push(link::Link {
                id: "peer".into(),
                mode: link::Mode::Pending,
                attempts: count,
            });
            links.mark_seen("peer");
        }));
        let _guard = data::start(links.clone());
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
    #[tokio::test(start_paused = true)]
    async fn failed_follow_preserves_exponential_retry_delay() {
        let links = link::Links::new();
        let attempts = links.add(link::Mode::Fail);
        links.mark_seen("peer");
        let _guard = data::start(links.clone());
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(249)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_millis(499)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }
    #[tokio::test(start_paused = true)]
    async fn panic_completion_retries_at_cooldown_without_periodic_polling() {
        let links = link::Links::new();
        let attempts = links.add(link::Mode::Panic);
        links.mark_seen("peer");
        let _guard = data::start(links.clone());
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let scans = links.scans.load(Ordering::SeqCst);
        tokio::time::advance(Duration::from_millis(14_999)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(links.scans.load(Ordering::SeqCst), scans);
        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
    #[tokio::test(start_paused = true)]
    async fn removing_last_carrier_cancels_retry_and_parks_supervisor() {
        let links = link::Links::new();
        let attempts = links.add(link::Mode::Fail);
        links.mark_seen("peer");
        let _guard = data::start(links.clone());
        settle().await;
        links.carrying.lock().unwrap().clear();
        links.notify();
        settle().await;
        let baseline = links.scans.load(Ordering::SeqCst);
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(15)).await;
            settle().await;
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(links.scans.load(Ordering::SeqCst), baseline);
    }
    #[tokio::test(start_paused = true)]
    async fn expired_carrier_parks_and_mark_seen_reactivates_it() {
        let links = link::Links::new();
        let attempts = links.add(link::Mode::Pending);
        links.seen.lock().unwrap().insert(
            "peer".into(),
            std::time::Instant::now() - Duration::from_secs(121),
        );
        let _guard = data::start(links.clone());
        settle().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        assert_eq!(links.scans.load(Ordering::SeqCst), 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        links.mark_seen("peer");
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
    #[tokio::test(start_paused = true)]
    async fn healthy_follow_stays_parked_without_watchdog() {
        let links = link::Links::new();
        let attempts = links.add(link::Mode::Pending);
        links.mark_seen("peer");
        let _guard = data::start(links.clone());
        settle().await;
        let baseline = links.scans.load(Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(15)).await;
        settle().await;
        assert_eq!(
            links.scans.load(Ordering::SeqCst),
            baseline,
            "healthy follow woke solely for the periodic watchdog"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
    #[tokio::test(start_paused = true)]
    async fn queued_old_cancellation_cannot_retire_same_id_replacement() {
        // Arrange re-add exactly between the empty snapshot and the next wait.
        // Cancellation of the old generation and the watch wake are both ready;
        // repeat to exercise both select orders, not just a sequential re-add.
        for _ in 0..64 {
            let links = link::Links::new();
            let old = links.add(link::Mode::Pending);
            links.mark_seen("peer");
            let guard = data::start(links.clone());
            await_attempts(&old, 1).await;
            settle().await;
            links.carrying.lock().unwrap().clear();
            let replacement = std::sync::Arc::new(std::sync::Mutex::new(None));
            let result = replacement.clone();
            let add = links.clone();
            *links.after_scan.lock().unwrap() = Some(Box::new(move || {
                *result.lock().unwrap() = Some(add.add(link::Mode::Pending));
            }));
            links.notify();
            settle().await;
            let replacement = replacement.lock().unwrap().clone().expect("re-added");
            await_attempts(&replacement, 1).await;
            settle().await;
            let scans = links.scans.load(Ordering::SeqCst);
            tokio::time::advance(Duration::from_secs(15)).await;
            settle().await;
            assert_eq!(old.load(Ordering::SeqCst), 1);
            assert_eq!(
                replacement.load(Ordering::SeqCst),
                1,
                "duplicate follow generation"
            );
            assert_eq!(links.scans.load(Ordering::SeqCst), scans);
            drop(guard);
            settle().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_active_supervisor_aborts_children_and_keeper() {
        let links = link::Links::new();
        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts = links.add(link::Mode::TrackPending(active.clone()));
        links.mark_seen("peer");
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let keep = tokio::spawn(std::future::pending());
        let keeper = keep.abort_handle();
        let guard = super::super::start(links.clone(), 1, vec![], tx, keep);
        await_attempts(&attempts, 1).await;
        assert_eq!(active.load(Ordering::SeqCst), 1);
        drop(guard);
        settle().await;
        assert_eq!(active.load(Ordering::SeqCst), 0, "follow leaked");
        assert!(keeper.is_finished(), "keeper leaked");
        links.notify();
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn removing_panicking_link_cancels_cooldown_before_readd() {
        let links = link::Links::new();
        let old = links.add(link::Mode::Panic);
        links.mark_seen("peer");
        let _guard = data::start(links.clone());
        await_attempts(&old, 1).await;
        settle().await;
        links.carrying.lock().unwrap().clear();
        links.notify();
        settle().await;
        let replacement = links.add(link::Mode::Pending);
        await_attempts(&replacement, 1).await;
        settle().await;
        let scans = links.scans.load(Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        assert_eq!(old.load(Ordering::SeqCst), 1);
        assert_eq!(replacement.load(Ordering::SeqCst), 1);
        assert_eq!(links.scans.load(Ordering::SeqCst), scans);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_unpolled_supervisor_aborts_keeper() {
        let links = link::Links::new();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let keep = tokio::spawn(std::future::pending());
        let keeper = keep.abort_handle();
        let guard = super::super::start(links, 1, vec![], tx, keep);
        // No await: the spawned supervisor cannot have been polled yet.
        drop(guard);
        settle().await;
        let finished = keeper.is_finished();
        keeper.abort(); // Clean up even when exercising the leaking baseline.
        assert!(
            finished,
            "keeper detached when unpolled supervisor was dropped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_subscription_stops_supervisor() {
        let links = link::Links::new();
        let guard = data::start(links.clone());
        settle().await;
        drop(guard);
        settle().await;
        let attempts = links.add(link::Mode::Fail);
        links.mark_seen("peer");
        tokio::time::advance(Duration::from_secs(60)).await;
        settle().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        assert_eq!(links.scans.load(Ordering::SeqCst), 1);
    }
}
