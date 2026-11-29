use super::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct CountingAllocator;

thread_local! {
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

fn record_allocation() {
    let _ = ALLOCATIONS.try_with(|count| {
        if let Some(n) = count.get() {
            count.set(Some(n + 1));
        }
    });
}

// SAFETY: every operation forwards its unchanged layout and pointer to System.
// The thread-local counter neither allocates nor changes allocation ownership.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        // SAFETY: the caller supplies a valid layout for System.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        // SAFETY: the caller supplies a valid layout for System.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr/layout belong to the System allocation being freed.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_allocation();
        // SAFETY: the caller supplies System's pointer/layout and valid size.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn oversized_charge_is_refused_without_poisoning_the_budget() {
    let budget = LocalUploads::default();
    let napplet = NappletIdentity::new("upload", "artifact");
    assert!(budget.charge(&napplet, 1));
    assert!(!budget.charge(&napplet, u64::MAX));
    assert!(budget.charge(&napplet, LOCAL_BUDGET_BYTES - 1));
    assert!(!budget.charge(&napplet, 1));
    budget.refund(&napplet, LOCAL_BUDGET_BYTES - 1);
    assert!(budget.charge(&napplet, LOCAL_BUDGET_BYTES - 1));
}

#[test]
fn expiry_releases_only_old_charges() {
    let budget = LocalUploads::default();
    let napplet = NappletIdentity::new("upload", "artifact");
    assert!(budget.charge(&napplet, 10));
    assert!(budget.charge(&napplet, LOCAL_BUDGET_BYTES - 10));
    {
        let mut spent = budget.spent.lock().unwrap();
        let entries = &mut spent.get_mut(&napplet).unwrap().entries;
        entries[0].0 = Instant::now() - LOCAL_WINDOW;
    }
    assert!(budget.charge(&napplet, 10));
    assert!(!budget.charge(&napplet, 1));
    budget.refund(&napplet, LOCAL_BUDGET_BYTES - 10);
    assert!(budget.charge(&napplet, LOCAL_BUDGET_BYTES - 10));
    assert!(!budget.charge(&napplet, 1));
}

#[test]
fn refund_removes_only_the_newest_matching_charge() {
    let budget = LocalUploads::default();
    let napplet = NappletIdentity::new("upload", "artifact");
    assert!(budget.charge(&napplet, 10));
    assert!(budget.charge(&napplet, 10));
    {
        let mut spent = budget.spent.lock().unwrap();
        let entries = &mut spent.get_mut(&napplet).unwrap().entries;
        entries[0].0 = Instant::now() - LOCAL_WINDOW;
    }
    budget.refund(&napplet, 10);
    budget.refund(&napplet, 999);
    assert!(budget.charge(&napplet, LOCAL_BUDGET_BYTES));
    assert!(!budget.charge(&napplet, 1));
}

#[test]
fn budgets_are_isolated_between_napplets() {
    let budget = LocalUploads::default();
    let first = NappletIdentity::new("first", "artifact");
    let second = NappletIdentity::new("second", "artifact");
    assert!(budget.charge(&first, LOCAL_BUDGET_BYTES));
    budget.refund(&second, LOCAL_BUDGET_BYTES);
    assert!(!budget.charge(&first, 1));
    assert!(budget.charge(&second, LOCAL_BUDGET_BYTES));
    budget.refund(&first, LOCAL_BUDGET_BYTES);
    assert!(budget.charge(&first, LOCAL_BUDGET_BYTES));
    assert!(!budget.charge(&second, 1));
}

#[test]
fn concurrent_charges_cannot_overspend() {
    let budget = std::sync::Arc::new(LocalUploads::default());
    let napplet = NappletIdentity::new("upload", "artifact");
    let mut workers = Vec::new();
    for _ in 0..8 {
        let budget = budget.clone();
        let napplet = napplet.clone();
        workers.push(std::thread::spawn(move || {
            budget.charge(&napplet, LOCAL_BUDGET_BYTES / 4)
        }));
    }
    let accepted: usize = workers
        .into_iter()
        .map(|w| usize::from(w.join().unwrap()))
        .sum();
    assert_eq!(accepted, 4);
    assert!(!budget.charge(&napplet, 1));
}

#[test]
fn exhausted_budget_checks_do_not_allocate() {
    let budget = LocalUploads::default();
    let napplet = NappletIdentity::new("upload", "artifact");
    assert!(budget.charge(&napplet, LOCAL_BUDGET_BYTES));
    ALLOCATIONS.with(|count| count.set(Some(0)));
    let mut refused = true;
    for _ in 0..100 {
        refused &= !budget.charge(&napplet, 1);
    }
    let allocations = ALLOCATIONS.with(|count| count.replace(None).unwrap());
    assert!(refused);
    assert_eq!(allocations, 0, "exhausted-budget check cloned its identity");
}
