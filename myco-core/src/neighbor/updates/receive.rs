//! Receiving: the standing update subscriptions, and the one hand-off to
//! the runtime's [`UpdateSink`].

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use nostr::{Event, Filter};
use tokio::sync::{broadcast, mpsc};

use super::super::data::AbortOnDrop;
use super::super::extensions::{MYCO_RELEASE, NAPPLET_UPDATES, NSITE_UPDATES};
use super::super::id::NeighborhoodId;
use super::super::Neighbors;
use super::{extension_for, kinds_for, UpdateSink};

impl Neighbors {
    /// Where updates from linked peers are handed, and start receiving them:
    /// the standing update subscriptions open, and every update that lands
    /// here from a peer goes to `sink`. Set once, from within a Tokio
    /// runtime; runs for as long as `self` lives.
    pub fn on_update(self: &Arc<Self>, sink: UpdateSink) {
        if self.on_update.set(sink).is_err() {
            return;
        }
        tokio::spawn(receive_updates(Arc::downgrade(self)));
    }

    /// Hand `event`, kept in `n`, to the runtime if it is an update under an
    /// extension this device gets there.
    fn offer_update(&self, n: NeighborhoodId, event: Event) {
        let Some(extension) = extension_for(event.kind.as_u16()) else {
            return;
        };
        let Some(sink) = self.on_update.get() else {
            return;
        };
        if self.record(n).is_some_and(|r| r.policy.gets(extension)) {
            sink(n, extension, event);
        }
    }

    /// What the standing subscription in each neighborhood asks for: the
    /// kinds of every update extension this device gets there. Neighborhoods
    /// where it gets none are left out.
    fn update_filters(&self) -> BTreeMap<NeighborhoodId, Vec<Filter>> {
        if self.links.is_none() {
            return BTreeMap::new();
        }
        self.records()
            .into_iter()
            .filter_map(|r| {
                let kinds: Vec<nostr::Kind> = [NAPPLET_UPDATES, NSITE_UPDATES, MYCO_RELEASE]
                    .into_iter()
                    .filter(|ext| r.policy.gets(ext))
                    .flat_map(kinds_for)
                    .collect();
                (!kinds.is_empty()).then(|| (r.id, vec![Filter::new().kinds(kinds)]))
            })
            .collect()
    }
}

/// One neighborhood's standing update subscription.
struct Standing {
    filters: Vec<Filter>,
    _follow: AbortOnDrop,
    _again: AbortOnDrop,
}

/// Keep the standing subscriptions matched to the neighborhoods, and hand
/// every update that arrives to the sink: what lands in a scope from a peer,
/// whichever way it came, and what a peer in reach sends again.
async fn receive_updates(neighbors: Weak<Neighbors>) {
    let (mut kept, mut changes, mut neighborhoods) = {
        let Some(this) = neighbors.upgrade() else {
            return;
        };
        (
            this.live_events(),
            this.links.as_ref().map(|l| l.watch()),
            this.neighborhood_changes.subscribe(),
        )
    };
    let (again_tx, mut again) = mpsc::unbounded_channel::<(NeighborhoodId, Event)>();
    let mut standing: BTreeMap<NeighborhoodId, Standing> = BTreeMap::new();
    // Subscribe before the first snapshot. `changed()` consumes a version
    // before reconciling, never after: a mutation during reconciliation stays
    // pending for the next pass, and bursts coalesce into the latest snapshot.
    let mut stale = true;
    loop {
        if stale {
            stale = false;
            let Some(this) = neighbors.upgrade() else {
                return;
            };
            let wanted = this.update_filters();
            standing.retain(|n, s| wanted.get(n) == Some(&s.filters));
            for (n, filters) in wanted {
                if standing.contains_key(&n) {
                    continue;
                }
                let Some((follow, mut rx)) = this.follow_links(n, filters.clone()) else {
                    continue;
                };
                let tx = again_tx.clone();
                let forward = tokio::spawn(async move {
                    while let Some(event) = rx.recv().await {
                        if tx.send((n, event)).is_err() {
                            return;
                        }
                    }
                });
                standing.insert(
                    n,
                    Standing {
                        filters,
                        _follow: follow,
                        _again: AbortOnDrop(forward),
                    },
                );
            }
        }
        let changed = async {
            match changes.as_mut() {
                Some(c) => c.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            got = kept.recv() => match got {
                // From a peer, the first time it is kept here: this device's
                // own shares and publishes are not offered back to it.
                Ok(k) if !k.provenance.mine && !k.again => {
                    let Some(this) = neighbors.upgrade() else { return };
                    this.offer_update(k.n, k.event);
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::debug!(missed, "update hand-off fell behind");
                }
                Err(broadcast::error::RecvError::Closed) => return,
            },
            Some((n, event)) = again.recv() => {
                let Some(this) = neighbors.upgrade() else { return };
                this.offer_update(n, event);
            }
            open = changed => {
                if !open {
                    changes = None;
                }
                stale = true;
            }
            changed = neighborhoods.changed() => {
                if changed.is_err() {
                    return;
                }
                stale = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};

    impl Neighbors {
        /// Expose the real receiver only to tests so they can synchronously
        /// drive its first reconciliation, rather than guessing executor timing.
        pub(crate) fn update_receiver_for_test(
            self: &Arc<Self>,
            sink: UpdateSink,
        ) -> impl Future<Output = ()> + Send + 'static {
            assert!(self.on_update.set(sink).is_ok());
            receive_updates(Arc::downgrade(self))
        }
    }

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn active_neighbors() -> (Arc<Neighbors>, NeighborhoodId, std::path::PathBuf) {
        use crate::neighbor::host::{NoAsker, Seams};
        let dir = std::env::temp_dir().join(format!(
            "myco-standing-active-{}",
            crate::neighbor::id::token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let links = Arc::new(crate::neighbor::link::Links::open(&dir));
        let neighbors = Arc::new(Neighbors::open(
            &dir,
            Seams {
                peers: Arc::new(crate::neighbor::LinkPeers(Some(links.clone()))),
                asker: Arc::new(NoAsker),
                scoped_stores: Arc::new(crate::neighbor::data::MemStores::default()),
                scoped_blobs: Arc::new(nsite_deck::testing::MemBlobs::new()),
                links: Some(links),
            },
        ));
        neighbors.set_nearby(false);
        let id = neighbors.create_local("Club", false).id;
        for extension in [NSITE_UPDATES, MYCO_RELEASE] {
            neighbors.set_extension(id, extension, false, false);
        }
        neighbors.set_extension(id, NAPPLET_UPDATES, false, true);
        (neighbors, id, dir)
    }

    async fn wait_for_tasks(expected: usize) {
        let metrics = tokio::runtime::Handle::current().metrics();
        // Scoped writes have their own two-second debounce after add/leave;
        // allow that unrelated writer to finish as well. We still require all
        // standing tasks to disappear, not merely a lower task count.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while metrics.num_alive_tasks() != expected {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "expected {expected} receiver child tasks, found {}",
                metrics.num_alive_tasks()
            )
        });
    }

    #[tokio::test]
    async fn disabling_get_cancels_standing_tasks_and_rejects_late_updates() {
        use crate::neighbor::data::Provenance;
        use nostr::{EventBuilder, Keys, Kind};
        let (neighbors, id, dir) = active_neighbors();
        let offers = Arc::new(AtomicUsize::new(0));
        let offered = offers.clone();
        let mut receiver =
            Box::pin(neighbors.update_receiver_for_test(Arc::new(move |_, _, _| {
                offered.fetch_add(1, Ordering::SeqCst);
            })));
        assert!(futures_util::poll!(receiver.as_mut()).is_pending());
        // No network links are installed, but the real follow supervisor,
        // keeper, and forwarding task must all be alive for this standing scope.
        wait_for_tasks(3).await;
        tokio::task::yield_now().await;
        let keys = Keys::generate();
        let event = |name| {
            EventBuilder::new(Kind::from(myco_napplet_runtime::KIND_NAMED), "")
                .tags([nostr::Tag::identifier(name)])
                .sign_with_keys(&keys)
                .unwrap()
        };
        neighbors
            .scoped
            .add(id, event("before"), Provenance::pulled(), None)
            .await
            .unwrap();
        assert!(futures_util::poll!(receiver.as_mut()).is_pending());
        assert_eq!(
            offers.load(Ordering::SeqCst),
            1,
            "positive delivery control"
        );

        neighbors.set_extension(id, NAPPLET_UPDATES, false, false);
        // An arrival already in flight after the policy write must not reach
        // the sink, regardless of select!'s ordering of event and change branches.
        neighbors
            .scoped
            .add(id, event("after"), Provenance::pulled(), None)
            .await
            .unwrap();
        assert!(futures_util::poll!(receiver.as_mut()).is_pending());
        wait_for_tasks(0).await;
        assert_eq!(offers.load(Ordering::SeqCst), 1, "Get is now disabled");
        drop(receiver);
        drop(neighbors);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn active_receiver_is_woken_by_owner_drop_and_cancels_all_children() {
        let (neighbors, _, dir) = active_neighbors();
        let scoped = Arc::downgrade(&neighbors.scoped);
        let mut receiver = Box::pin(receive_updates(Arc::downgrade(&neighbors)));
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(receiver.as_mut().poll(&mut cx).is_pending());
        wait_for_tasks(3).await;
        tokio::task::yield_now().await;
        assert!(receiver.as_mut().poll(&mut cx).is_pending());
        wakes.0.store(0, Ordering::SeqCst);
        drop(neighbors);
        assert!(
            wakes.0.load(Ordering::SeqCst) > 0,
            "owner drop must wake the receiver"
        );
        assert!(receiver.as_mut().poll(&mut cx).is_ready());
        wait_for_tasks(0).await;
        assert!(
            scoped.upgrade().is_none(),
            "keeper must release its scoped store"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn forgetting_a_neighborhood_cancels_its_standing_tasks() {
        let (neighbors, id, dir) = active_neighbors();
        let mut receiver = Box::pin(receive_updates(Arc::downgrade(&neighbors)));
        assert!(futures_util::poll!(receiver.as_mut()).is_pending());
        wait_for_tasks(3).await;
        tokio::task::yield_now().await;
        assert!(neighbors.forget(id));
        assert!(futures_util::poll!(receiver.as_mut()).is_pending());
        wait_for_tasks(0).await;
        drop(receiver);
        drop(neighbors);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn turning_nearby_off_cancels_only_its_standing_tasks() {
        let (neighbors, _, dir) = active_neighbors();
        neighbors.set_nearby(true);
        let mut receiver = Box::pin(receive_updates(Arc::downgrade(&neighbors)));
        assert!(futures_util::poll!(receiver.as_mut()).is_pending());
        wait_for_tasks(6).await;
        tokio::task::yield_now().await;
        neighbors.set_nearby(false);
        assert!(futures_util::poll!(receiver.as_mut()).is_pending());
        wait_for_tasks(3).await;
        drop(receiver);
        wait_for_tasks(0).await;
        drop(neighbors);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn idle_receiver_has_no_periodic_wake_and_stops_when_owner_drops() {
        use crate::neighbor::host::{NoAsker, Seams};
        let dir = std::env::temp_dir().join(format!(
            "myco-standing-idle-{}",
            crate::neighbor::id::token()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let neighbors = Arc::new(Neighbors::open(
            &dir,
            Seams {
                peers: Arc::new(crate::neighbor::LinkPeers(None)),
                asker: Arc::new(NoAsker),
                scoped_stores: Arc::new(crate::neighbor::data::MemStores::default()),
                scoped_blobs: Arc::new(nsite_deck::testing::MemBlobs::new()),
                links: None,
            },
        ));
        let mut receiver = Box::pin(receive_updates(Arc::downgrade(&neighbors)));
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(receiver.as_mut().poll(&mut cx).is_pending());
        // Settle the old interval's immediate first tick before measuring.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(receiver.as_mut().poll(&mut cx).is_pending());
        wakes.0.store(0, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_secs(31)).await;
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0, "idle receiver woke");
        drop(neighbors);
        assert!(receiver.as_mut().poll(&mut cx).is_ready());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
