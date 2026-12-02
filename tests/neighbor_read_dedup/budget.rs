// Algorithmic surrogate only: instrumented IDs, immediate held(), and a
// pass-through filter seam. run.py inserts the exact production read() above tests.
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
pub type HashSet<T> = std::collections::HashSet<
    T,
    std::hash::BuildHasherDefault<std::collections::hash_map::DefaultHasher>,
>;
static EQ: AtomicUsize = AtomicUsize::new(0);
static HASH: AtomicUsize = AtomicUsize::new(0);
#[derive(Clone, Copy, Debug)]
pub struct EventId(u64);
impl PartialEq for EventId {
    fn eq(&self, other: &Self) -> bool {
        EQ.fetch_add(1, Ordering::Relaxed);
        self.0 == other.0
    }
}
impl Eq for EventId {}
impl Hash for EventId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        HASH.fetch_add(1, Ordering::Relaxed);
        self.0.hash(state);
    }
}
#[derive(Clone, Debug)]
pub struct Event {
    id: EventId,
}
#[derive(Clone)]
pub struct Filter;
#[derive(Debug)]
pub struct NeighborError;
pub struct Session;
impl Session {
    fn identity(&self) {}
}
fn allowed(_: &Session) -> Result<(), NeighborError> {
    Ok(())
}
pub struct NapContext {
    neighbor: Held,
}
pub struct Held {
    events: Vec<Event>,
}
impl Held {
    async fn held(&self, _: (), _: &str, _: Vec<Filter>) -> Result<Vec<Event>, NeighborError> {
        Ok(self.events.clone())
    }
}
fn matching(_: &[Filter], events: Vec<Event>) -> impl Iterator<Item = Event> {
    events.into_iter()
}
fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("surrogate unexpectedly suspended"),
    }
}
// EXACT_READ
#[test]
fn quota_sized_read_stays_within_id_operation_budget() {
    let n = 10_000;
    for duplicate_heavy in [false, true] {
        let events = (0..n)
            .map(|i| Event {
                id: EventId(if duplicate_heavy { i % 100 } else { i }),
            })
            .collect();
        let ctx = NapContext {
            neighbor: Held { events },
        };
        EQ.store(0, Ordering::Relaxed);
        HASH.store(0, Ordering::Relaxed);
        let out = block_on(read(&ctx, &Session, &["a".into(), "b".into()], &[Filter])).unwrap();
        let eq = EQ.load(Ordering::Relaxed);
        let hash = HASH.load(Ordering::Relaxed);
        assert_eq!(out.len(), if duplicate_heavy { 100 } else { n as usize });
        assert!(out.iter().enumerate().all(|(i, e)| e.id.0 == i as u64));
        println!(
            "duplicate_heavy={duplicate_heavy} inputs={} eq={eq} hash={hash} budget={}",
            2 * n,
            100 * 2 * n
        );
        assert!(
            eq + hash <= (100 * 2 * n) as usize,
            "ID admission exceeded linear operation budget: eq={eq}, hash={hash}"
        );
    }
}
