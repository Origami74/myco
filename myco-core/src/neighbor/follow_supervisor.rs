//! Follow task lifecycle, independent of storage and transport. Tests run both
//! as ordinary core unit tests and via the small resource-bounded harness.
use std::{collections::BTreeMap, future::Future, sync::Arc, time::Duration};

pub(super) trait Links: Send + Sync + 'static {
    type Link: Send + 'static;
    type Event: Send + 'static;
    type Filter: Clone + Send + 'static;
    type Neighborhood: Copy + Send + 'static;
    fn watch(&self) -> tokio::sync::watch::Receiver<u64>;
    fn carrying(&self, n: Self::Neighborhood) -> Vec<Self::Link>;
    fn id(link: &Self::Link) -> &str;
    fn reachable(&self, id: &str) -> bool;
    fn follow(
        self: Arc<Self>,
        link: Self::Link,
        n: Self::Neighborhood,
        filters: Vec<Self::Filter>,
        tx: tokio::sync::mpsc::Sender<Self::Event>,
    ) -> impl Future<Output = ()> + Send;
}

pub(super) fn start<L: Links>(
    links: Arc<L>,
    n: L::Neighborhood,
    filters: Vec<L::Filter>,
    tx: tokio::sync::mpsc::Sender<L::Event>,
    keep: tokio::task::JoinHandle<()>,
) -> AbortOnDrop {
    // Wrap before spawning: cancellation may precede the supervisor's first poll.
    let keep = AbortOnDrop(keep);
    AbortOnDrop(tokio::spawn(async move {
        let _keep = keep;
        // Subscribe before scanning so changes between scan and wait are retained.
        let mut changes = links.watch();
        let mut tasks = tokio::task::JoinSet::new();
        let mut following: BTreeMap<String, tokio::task::AbortHandle> = BTreeMap::new();
        let mut failures: BTreeMap<String, u32> = BTreeMap::new();
        loop {
            let carrying = links.carrying(n);
            following.retain(|id, task| {
                let retained = carrying.iter().any(|l| L::id(l) == id);
                if !retained {
                    task.abort();
                }
                retained
            });
            failures.retain(|id, _| carrying.iter().any(|l| L::id(l) == id));
            for link in carrying {
                if following.contains_key(L::id(&link)) || !links.reachable(L::id(&link)) {
                    continue;
                }
                let id = L::id(&link).to_owned();
                let fails = failures.entry(id.clone()).or_default();
                let task = tasks.spawn(follow_link(
                    links.clone(),
                    link,
                    n,
                    filters.clone(),
                    tx.clone(),
                    retry_after(*fails),
                ));
                *fails = fails.saturating_add(1);
                following.insert(id, task);
            }
            // Joining is the completion signal, including panics. A message from
            // inside the child can precede JoinHandle::is_finished(), so neither
            // message delivery nor an is_finished scan can replace this wait.
            tokio::select! {
                changed = changes.changed() => {
                    if changed.is_err() { break; }
                }
                Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                    let (task_id, held) = match result {
                        Ok((task_id, held)) => (task_id, Some(held)),
                        Err(error) => {
                            if !error.is_cancelled() {
                                tracing::warn!(%error, "peer follow task ended unexpectedly");
                            }
                            (error.id(), None)
                        }
                    };
                    // The task ID is the generation: an aborted/queued old
                    // completion cannot remove or reset a replacement follow.
                    let current = following.iter().find_map(|(id, task)| {
                        (task.id() == task_id).then(|| id.clone())
                    });
                    if let Some(id) = current {
                        following.remove(&id);
                        if let Some(held) = held {
                            if held { failures.remove(&id); }
                        } else {
                            // Preserve bounded panic recovery without spinning
                            // on a persistently panicking child. This is a real
                            // retry deadline, not a periodic idle watchdog.
                            let cooldown = tasks.spawn(async {
                                tokio::time::sleep(RETRY_FOLLOW).await;
                                false
                            });
                            following.insert(id, cooldown);
                        }
                    }
                }
            }
        }
        // JoinSet aborts all remaining follows and retry sleepers on drop.
    }))
}

fn retry_after(failures: u32) -> Duration {
    Duration::from_millis(250)
        .saturating_mul(1u32 << failures.min(10))
        .min(RETRY_FOLLOW)
}

async fn follow_link<L: Links>(
    links: Arc<L>,
    link: L::Link,
    n: L::Neighborhood,
    filters: Vec<L::Filter>,
    tx: tokio::sync::mpsc::Sender<L::Event>,
    wait: Duration,
) -> bool {
    let started = std::time::Instant::now();
    links.follow(link, n, filters, tx).await;
    let held = started.elapsed() >= RETRY_FOLLOW;
    if !held {
        tokio::time::sleep(wait).await;
    }
    held
}

/// Longest short-failure backoff and panic recovery delay.
const RETRY_FOLLOW: Duration = Duration::from_secs(15);
pub(crate) struct AbortOnDrop(pub(crate) tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
#[path = "follow_supervisor_tests.rs"]
mod tests;
