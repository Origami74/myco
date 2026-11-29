// Allocation instrumentation is harness-only; no global allocator changes in app.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
struct CountAlloc;
static MEASURE: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for CountAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if MEASURE.load(Ordering::Relaxed) { ALLOCS.fetch_add(1, Ordering::Relaxed); BYTES.fetch_add(layout.size(), Ordering::Relaxed); }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) { unsafe { System.dealloc(p, layout) } }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if MEASURE.load(Ordering::Relaxed) { ALLOCS.fetch_add(1, Ordering::Relaxed); BYTES.fetch_add(size, Ordering::Relaxed); }
        unsafe { System.realloc(p, layout, size) }
    }
}
#[global_allocator] static ALLOCATOR: CountAlloc = CountAlloc;
fn state() -> PublicNodes { PublicNodes { inner: Mutex::new(Inner::default()) } }
fn node(npub: &str, created_at: u64) -> PublicNode { PublicNode { npub: npub.into(), udp: vec!["8.8.8.8:2121".parse().unwrap()], created_at, valid_until: 10000 } }
#[test]
fn idle_planner_does_not_allocate_for_directory_or_recommendations() {
    // Fixtures/clock/connected are built BEFORE measurement. Empty connected
    // must not scan/index the whole directory, even behind closed gates.
    let mut total = 0;
    for size in [0, 256] {
        for offline_only in [false, true] {
            let p = state();
            for i in 0..size { let n = node(&format!("node-{i}"), 1); p.lock().directory.insert(n.npub.clone(), n); }
            let connected = HashSet::new();
            ALLOCS.store(0, Ordering::Relaxed); BYTES.store(0, Ordering::Relaxed);
            MEASURE.store(true, Ordering::Relaxed);
            let plan = p.plan(1000000, Gate { offline_only, internet_down: false, node_live: true }, &connected);
            MEASURE.store(false, Ordering::Relaxed);
            let count = ALLOCS.load(Ordering::Relaxed); let bytes = BYTES.load(Ordering::Relaxed);
            println!("directory={size} offline_only={offline_only} allocations={count} bytes={bytes}");
            assert_eq!(plan, TickPlan::default());
            total += count;
        }
    }
    assert_eq!(total, 0, "idle planning should not allocate temporary membership indexes or owned recommendations");
}
#[test]
fn real_planner_membership_gates_ranking_and_scheduling() {
    // Every membership source, including expired directory and removed picks;
    // owned unknowns must remain untouched. No classification based on dials.
    let p = state();
    let rec = SHIPPED_RECOMMENDED[0].1;
    let names = ["directory", rec, "added", "preselected", "unknown", "overlap"];
    {
        let mut s = p.lock();
        let mut expired = node("directory", 1); expired.valid_until = 0;
        s.directory.insert("directory".into(), expired);
        s.settings.added.extend(["added".into(), "overlap".into()]);
        s.settings.preselected.extend([("preselected".into(), 0), ("overlap".into(), 0)]);
        s.settings.removed.insert("preselected".into());
        s.directory.insert("overlap".into(), node("overlap", 1));
        for n in names { s.dials.insert(n.into(), DialState { failures: 5, last_error: "old".into(), last_attempt_ms: 1 }); }
    }
    let connected = names.into_iter().map(str::to_string).collect();
    let plan = p.plan(1000000, Gate { offline_only: true, internet_down: false, node_live: true }, &connected);
    let mut expected: Vec<String> = names.iter().filter(|n| **n != "unknown").map(|n| n.to_string()).collect(); expected.sort();
    assert_eq!(plan.disconnect, expected);
    assert!(!plan.fetch && plan.connect.is_empty());
    for n in names { let s = p.lock(); let d = &s.dials[n]; assert_eq!(d.failures, if n == "unknown" {5} else {0}); assert_eq!(d.last_error, if n == "unknown" {"old"} else {""}); }
    p.lock().dials.remove("directory");
    assert!(!p.plan(1000000, Gate { offline_only: true, internet_down: false, node_live: true }, &connected).disconnect.contains(&"directory".into()));
    assert!(p.plan(1000000, Gate { offline_only: true, internet_down: false, node_live: false }, &connected).disconnect.is_empty());
    // Ranking and in-flight accounting: shipped order beats advert age.
    let p = state();
    { let mut s = p.lock(); s.settings.enabled = true; s.foreground = true;
      for (i,n) in [SHIPPED_RECOMMENDED[1].1, "newest", SHIPPED_RECOMMENDED[0].1].iter().enumerate() { s.settings.added.insert(n.to_string()); s.directory.insert(n.to_string(), node(n, 100+i as u64)); }
    }
    let gate = Gate { offline_only: false, internet_down: false, node_live: true };
    let first = p.plan(1000000, gate, &HashSet::new());
    assert!(first.fetch);
    assert_eq!(first.connect.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec![SHIPPED_RECOMMENDED[0].1, SHIPPED_RECOMMENDED[1].1]);
    assert!(p.plan(1000001, gate, &HashSet::new()).connect.is_empty());
    assert_eq!(p.plan(1030000, gate, &HashSet::new()).connect, first.connect);
    assert_eq!(p.lock().dials[SHIPPED_RECOMMENDED[0].1].failures, 1);
}
