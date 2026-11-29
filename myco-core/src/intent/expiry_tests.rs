use super::*;
use std::time::Duration;

#[test]
fn mutations_invalidate_even_an_empty_cache() {
    let now = Instant::now();
    let mut state = ExpiryCache::<Vec<Instant>>::default();
    state.sweep(now, false, |_| None);
    state.sweep(now, false, |_| panic!("empty cache must skip"));
    state.push(now);
    let mut visited = false;
    state.sweep(now, false, |entries| {
        visited = true;
        entries.iter().copied().min()
    });
    assert!(visited);
    // A whole-collection replacement, like install-review partitioning.
    *state = vec![now - Duration::from_secs(1)];
    state.sweep(now, false, |entries| {
        entries.clear();
        None
    });
    assert!(state.is_empty());
}

#[test]
fn cooldown_is_due_at_equality() {
    let now = Instant::now();
    let deadline = now + Duration::from_millis(750);
    let mut state = ExpiryCache::<Vec<Instant>>::default();
    state.push(deadline);
    state.sweep(now, true, |_| Some(deadline));
    state.sweep(deadline - Duration::from_nanos(1), true, |_| {
        panic!("too early")
    });
    let mut visited = false;
    state.sweep(deadline, true, |_| {
        visited = true;
        None
    });
    assert!(visited);
}

#[test]
fn strict_deadlines_do_not_visit_entries_at_equality() {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(60);
    let mut state = ExpiryCache::<Vec<Instant>>::default();
    state.push(deadline);
    state.sweep(now, false, |_| Some(deadline));
    state.sweep(deadline, false, |_| panic!("strict TTL has not expired"));
    let mut visited = false;
    state.sweep(deadline + Duration::from_nanos(1), false, |entries| {
        visited = true;
        entries.clear();
        None
    });
    assert!(visited);
}

#[test]
fn unchanged_collections_are_not_visited_before_their_deadline() {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(60);
    let mut state = ExpiryCache::<Vec<Instant>>::default();
    state.push(deadline);
    let mut visits = 0;
    for _ in 0..1000 {
        state.sweep(now, false, |entries| {
            visits += entries.len();
            entries.iter().copied().min()
        });
    }
    assert_eq!(visits, 1, "only the first poll may visit unchanged entries");
}
