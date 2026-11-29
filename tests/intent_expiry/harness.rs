//! Focused exact-source sweep harness. Only surrounding host/transport types
//! and logging are stubbed; expiry.rs and sweep.rs are compiled unchanged.
#![allow(dead_code)]
extern crate self as tracing;
#[macro_export]
macro_rules! info {
    ($($tokens:tt)*) => {};
}

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
#[path = "../../myco-core/src/intent/expiry.rs"]
mod expiry;
use expiry::ExpiryCache;
#[path = "../../myco-core/src/intent/sweep.rs"]
mod sweep;

const PENDING_INTENT_TTL: Duration = Duration::from_secs(60);
const CHOOSER_TTL: Duration = Duration::from_secs(300);
const AWAITING_INSTALL_TTL: Duration = Duration::from_secs(600);
const INVOKE_COOLDOWN: Duration = Duration::from_millis(750);
const INVOKE_FAILED: &str = "invoke failed";
struct Request(u64);
impl Request {
    fn failed(&self, error: &str) -> (u64, String) {
        (self.0, error.into())
    }
}
fn reply(_: &Request, frame: (u64, String)) -> Vec<(u64, String)> {
    vec![frame]
}
struct PendingIntent {
    created: Instant,
    ttl: Duration,
    delivered: bool,
    request: Option<Request>,
    caller: String,
    bound: Option<String>,
    convention: String,
}
struct PendingChoice {
    created: Instant,
    caller: String,
}
struct AwaitingInstall {
    created: Instant,
}
#[derive(Default)]
struct IntentDesk {
    pending: Mutex<ExpiryCache<HashMap<String, PendingIntent>>>,
    choosers: Mutex<ExpiryCache<HashMap<String, PendingChoice>>>,
    awaiting: Mutex<ExpiryCache<Vec<AwaitingInstall>>>,
    last_invoke: Mutex<ExpiryCache<HashMap<String, Instant>>>,
}
#[derive(Default)]
struct NappletHost {
    intents: IntentDesk,
    replies: Mutex<Vec<(String, u64, String)>>,
    check_unlocked: std::sync::atomic::AtomicBool,
}
impl NappletHost {
    fn send_to(&self, caller: &str, frames: Vec<(u64, String)>) {
        // Same lock-order requirement as the real host: never send under pending.
        if self
            .check_unlocked
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            assert!(self.intents.pending.try_lock().is_ok());
        }
        self.replies.lock().unwrap().extend(
            frames
                .into_iter()
                .map(|(id, error)| (caller.into(), id, error)),
        );
    }
}

#[test]
fn bridge_poll_workload_schedules_each_collection_once() {
    let now = Instant::now();
    let host = NappletHost::default();
    host.intents
        .pending
        .lock()
        .unwrap()
        .insert("p".into(), pending(now, 1));
    host.intents.choosers.lock().unwrap().insert(
        "c".into(),
        PendingChoice {
            created: now,
            caller: "caller".into(),
        },
    );
    host.intents
        .awaiting
        .lock()
        .unwrap()
        .push(AwaitingInstall { created: now });
    host.intents
        .last_invoke
        .lock()
        .unwrap()
        .insert("w".into(), now);
    for poll in 0..1000 {
        host.sweep_intents(now + Duration::from_micros(poll));
    }
    assert_eq!(host.intents.pending.lock().unwrap().scans, 1);
    assert_eq!(host.intents.choosers.lock().unwrap().scans, 1);
    assert_eq!(host.intents.awaiting.lock().unwrap().scans, 1);
    assert_eq!(host.intents.last_invoke.lock().unwrap().scans, 1);
}

#[test]
fn boundaries_and_failure_replies_match_existing_rules() {
    let now = Instant::now();
    let host = NappletHost::default();
    host.check_unlocked
        .store(true, std::sync::atomic::Ordering::Relaxed);
    host.intents
        .pending
        .lock()
        .unwrap()
        .insert("unbound".into(), pending(now, 1));
    let mut answered = pending(now, 2);
    answered.request = None;
    answered.bound = Some("handler".into());
    host.intents
        .pending
        .lock()
        .unwrap()
        .insert("answered".into(), answered);
    host.intents.choosers.lock().unwrap().insert(
        "c".into(),
        PendingChoice {
            created: now,
            caller: "caller".into(),
        },
    );
    host.intents
        .awaiting
        .lock()
        .unwrap()
        .push(AwaitingInstall { created: now });
    host.intents
        .last_invoke
        .lock()
        .unwrap()
        .insert("w".into(), now);
    host.sweep_intents(now);
    host.sweep_intents(now + INVOKE_COOLDOWN - Duration::from_nanos(1));
    assert_eq!(host.intents.last_invoke.lock().unwrap().len(), 1);
    host.sweep_intents(now + INVOKE_COOLDOWN);
    assert!(host.intents.last_invoke.lock().unwrap().is_empty());
    host.sweep_intents(now + PENDING_INTENT_TTL);
    assert_eq!(host.intents.pending.lock().unwrap().len(), 2);
    assert!(host.replies.lock().unwrap().is_empty());
    host.sweep_intents(now + PENDING_INTENT_TTL + Duration::from_nanos(1));
    assert!(host.intents.pending.lock().unwrap().is_empty());
    assert_eq!(
        *host.replies.lock().unwrap(),
        vec![("caller".into(), 1, INVOKE_FAILED.into())]
    );
    host.sweep_intents(now + CHOOSER_TTL);
    assert_eq!(host.intents.choosers.lock().unwrap().len(), 1);
    host.sweep_intents(now + CHOOSER_TTL + Duration::from_nanos(1));
    assert!(host.intents.choosers.lock().unwrap().is_empty());
    host.sweep_intents(now + AWAITING_INSTALL_TTL);
    assert_eq!(host.intents.awaiting.lock().unwrap().len(), 1);
    host.sweep_intents(now + AWAITING_INSTALL_TTL + Duration::from_nanos(1));
    assert!(host.intents.awaiting.lock().unwrap().is_empty());
    assert_eq!(
        host.replies.lock().unwrap().len(),
        1,
        "failure is sent exactly once"
    );
}

#[test]
fn earlier_insertions_and_ttl_edits_are_seen_on_the_next_poll() {
    let now = Instant::now();
    let host = NappletHost::default();
    host.intents
        .pending
        .lock()
        .unwrap()
        .insert("later".into(), pending(now, 1));
    host.sweep_intents(now);
    host.intents.pending.lock().unwrap().insert(
        "old".into(),
        pending(now - PENDING_INTENT_TTL - Duration::from_nanos(1), 2),
    );
    host.sweep_intents(now);
    assert!(!host.intents.pending.lock().unwrap().contains_key("old"));
    assert_eq!(host.replies.lock().unwrap()[0].1, 2);
    host.intents
        .pending
        .lock()
        .unwrap()
        .get_mut("later")
        .unwrap()
        .ttl = AWAITING_INSTALL_TTL;
    host.sweep_intents(now + PENDING_INTENT_TTL + Duration::from_secs(1));
    assert_eq!(host.intents.pending.lock().unwrap().len(), 1);
    host.sweep_intents(now + AWAITING_INSTALL_TTL);
    assert_eq!(host.intents.pending.lock().unwrap().len(), 1);
    host.sweep_intents(now + AWAITING_INSTALL_TTL + Duration::from_nanos(1));
    assert!(host.intents.pending.lock().unwrap().is_empty());
    assert_eq!(host.replies.lock().unwrap().len(), 2);
}

#[test]
fn window_cleanup_is_immediate_despite_future_cached_deadlines() {
    let now = Instant::now();
    let host = NappletHost::default();
    let mut bound = pending(now, 1);
    bound.bound = Some("handler".into());
    host.intents
        .pending
        .lock()
        .unwrap()
        .insert("bound".into(), bound);
    host.intents
        .pending
        .lock()
        .unwrap()
        .insert("other".into(), pending(now, 2));
    host.intents.choosers.lock().unwrap().insert(
        "c".into(),
        PendingChoice {
            created: now,
            caller: "handler".into(),
        },
    );
    host.intents
        .last_invoke
        .lock()
        .unwrap()
        .insert("handler".into(), now);
    host.sweep_intents(now);
    host.drop_intents_of("handler");
    assert!(!host.intents.pending.lock().unwrap().contains_key("bound"));
    assert!(host.intents.pending.lock().unwrap().contains_key("other"));
    assert!(host.intents.choosers.lock().unwrap().is_empty());
    assert!(host.intents.last_invoke.lock().unwrap().is_empty());
    assert!(host.replies.lock().unwrap().is_empty());
    host.sweep_intents(now);
    host.sweep_intents(now + PENDING_INTENT_TTL + Duration::from_nanos(1));
    assert_eq!(host.replies.lock().unwrap().len(), 1);
    assert_eq!(host.replies.lock().unwrap()[0].1, 2);
}

#[test]
fn concurrent_expiry_sweeps_remove_a_request_once() {
    let now = Instant::now();
    let host = std::sync::Arc::new(NappletHost::default());
    host.intents
        .pending
        .lock()
        .unwrap()
        .insert("p".into(), pending(now, 1));
    host.sweep_intents(now);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(9));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let host = host.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                host.sweep_intents(now + PENDING_INTENT_TTL + Duration::from_nanos(1));
            })
        })
        .collect();
    barrier.wait();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(host.replies.lock().unwrap().len(), 1);
    assert!(host.intents.pending.lock().unwrap().is_empty());
}

fn pending(created: Instant, id: u64) -> PendingIntent {
    PendingIntent {
        created,
        ttl: PENDING_INTENT_TTL,
        delivered: false,
        request: Some(Request(id)),
        caller: "caller".into(),
        bound: None,
        convention: "topic".into(),
    }
}
