//! Retry allocation accounting is confined to this unit-test binary and thread.
use super::*;
use std::alloc::{GlobalAlloc, Layout};
use std::cell::{Cell, RefCell};

pub(crate) struct CountingAllocator;

thread_local! {
    static ALLOCATIONS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    static LOCK_CONTENT: RefCell<Option<Arc<Content>>> = const { RefCell::new(None) };
    static LOCK_OBSERVATIONS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    static OUTSIDE_LOCK_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    static IN_LOCK_PROBE: Cell<bool> = const { Cell::new(false) };
}

fn record_allocation(bytes: usize) {
    let _ = ALLOCATIONS.try_with(|counts| {
        if let Some((calls, total)) = counts.get() {
            counts.set(Some((calls + 1, total + bytes)));
        }
    });
    // A first lock may allocate (macOS boxes its pthread mutexes): that
    // allocation re-enters here and must not probe again.
    if IN_LOCK_PROBE
        .try_with(|busy| busy.replace(true))
        .unwrap_or(true)
    {
        return;
    }
    let _ = LOCK_CONTENT.try_with(|slot| {
        let slot = slot.borrow();
        if let Some(content) = slot.as_ref() {
            if content.library.try_lock().is_ok() && content.sites.try_lock().is_ok() {
                OUTSIDE_LOCK_ALLOCATIONS.with(|count| count.set(count.get() + 1));
            }
            // The lock test has no competing callers. At allocations made with
            // `sites` held (host_label), `library` must already be released.
            if content.sites.try_lock().is_err() {
                let nested = content.library.try_lock().is_err();
                LOCK_OBSERVATIONS.with(|observations| {
                    let (seen, violations) = observations.get();
                    observations.set((seen + 1, violations + usize::from(nested)));
                });
            }
        }
    });
    let _ = IN_LOCK_PROBE.try_with(|busy| busy.set(false));
}

// No logging or allocating bookkeeping inside the allocator. Other test threads
// and Content's background tasks are deliberately outside the measured region.
// One test binary takes one #[global_allocator]. These counting allocators
// chain: each counts its own thread's measured section, then hands the call
// on. Order: content retry, mesh relay backlog, Blossom upload, frames.
#[global_allocator]
pub(crate) static ALLOCATOR: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        crate::mesh_relay::backlog_tests::ALLOCATOR.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        crate::mesh_relay::backlog_tests::ALLOCATOR.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record_allocation(size);
        crate::mesh_relay::backlog_tests::ALLOCATOR.realloc(ptr, layout, size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        crate::mesh_relay::backlog_tests::ALLOCATOR.dealloc(ptr, layout)
    }
}

pub(super) fn measured<T>(f: impl FnOnce() -> T) -> (T, (usize, usize)) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ALLOCATIONS.with(|counts| counts.set(None));
        }
    }
    ALLOCATIONS.with(|counts| assert!(counts.replace(Some((0, 0))).is_none()));
    let reset = Reset;
    let value = f();
    let counts = ALLOCATIONS.with(|counts| counts.get().unwrap());
    drop(reset);
    (value, counts)
}

pub(super) fn fixture(tag: &str) -> (Arc<Content>, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "myco-retry-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    (Arc::new(Content::open(&dir).unwrap()), dir)
}

pub(super) fn item(author: PublicKey, d_tag: Option<&str>, kind: LibraryKind) -> LibraryItem {
    let addr = SiteAddr {
        author,
        d_tag: d_tag.map(str::to_owned),
    };
    LibraryItem {
        author_npub: author.to_bech32().unwrap(),
        d_tag: addr.d_tag.clone(),
        title: String::new(),
        url_host: addr.host_label(),
        pinned: true,
        added_at: 0,
        kind,
        granted: vec![],
        denied: vec![],
        pointer: String::new(),
        reviewed: vec![],
        preinstalled: false,
        archetypes: None,
    }
}

#[test]
fn retriable_library_allocations_ignore_unrelated_metadata() {
    let (content, dir) = fixture("allocations");
    let author = Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
        .unwrap()
        .public_key();
    *content.library.lock().unwrap() = (0..16)
        .map(|_| item(author, Some("site"), LibraryKind::Nsite))
        .collect();
    // Warm any lazy initialization before accounting; setup and assertions are
    // never measured. Keep identity, order and vector capacity identical.
    drop(content.retriable_library_addrs());
    let (lean, lean_counts) = measured(|| content.retriable_library_addrs());
    for entry in content.library.lock().unwrap().iter_mut() {
        entry.title = "title".repeat(1024);
        entry.url_host = "unused-host".repeat(1024);
        entry.pointer = "pointer".repeat(1024);
        entry.granted = vec!["granted".repeat(1024); 8];
        entry.denied = vec!["denied".repeat(1024); 8];
        entry.reviewed = vec!["reviewed".repeat(1024); 8];
        entry.archetypes = Some(vec![
            LibraryArchetype {
                slug: "slug".repeat(1024),
                convention: "convention".repeat(1024),
                params: vec!["param".repeat(1024); 8],
            };
            8
        ]);
    }
    let (rich, rich_counts) = measured(|| content.retriable_library_addrs());
    assert_eq!(lean, rich);
    println!("retry allocation calls/bytes: lean={lean_counts:?}, rich={rich_counts:?}");
    assert_eq!(
        rich_counts, lean_counts,
        "retry selection must not clone unrelated library metadata"
    );
    drop(content);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn retriable_library_preserves_order_and_filters_only_non_retriable_entries() {
    let (content, dir) = fixture("filter");
    let author = Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
        .unwrap()
        .public_key();
    assert!(content.retriable_library_addrs().is_empty());
    let mut entries = vec![
        item(author, Some("missing"), LibraryKind::Nsite),
        item(author, Some("ready"), LibraryKind::Nsite),
        item(author, Some("napplet"), LibraryKind::Napplet),
        item(author, Some("unreachable"), LibraryKind::Nsite),
        item(author, Some("syncing"), LibraryKind::Nsite),
        item(author, Some("incomplete"), LibraryKind::Nsite),
        item(author, None, LibraryKind::Nsite),
        item(author, Some("unknown"), LibraryKind::Nsite),
        item(author, Some("missing"), LibraryKind::Nsite),
    ];
    // Invalid manually edited npubs are ignored, even on nsites.
    let mut invalid = entries[0].clone();
    invalid.author_npub = "not-an-npub".to_owned();
    entries.insert(1, invalid);
    entries[0].pinned = false; // Existing selection does not filter by pin.
    for entry in &entries {
        if let Some(addr) = library_addr(entry) {
            if let Some(state @ ("ready" | "syncing" | "unreachable" | "incomplete" | "unknown")) =
                addr.d_tag.as_deref()
            {
                content.sites.lock().unwrap().insert(
                    addr.host_label(),
                    SiteStatusView {
                        host: addr.host_label(),
                        author_npub: entry.author_npub.clone(),
                        d_tag: addr.d_tag.clone(),
                        title: String::new(),
                        state: state.to_owned(),
                        files_pulled: 0,
                        files_total: 0,
                        message: String::new(),
                        update_available: false,
                        update_pulled: 0,
                        update_total: 0,
                    },
                );
            }
        }
    }
    *content.library.lock().unwrap() = entries;
    let expected: Vec<_> = [
        Some("missing"),
        Some("unreachable"),
        Some("incomplete"),
        None,
        Some("unknown"),
        Some("missing"),
    ]
    .into_iter()
    .map(|d_tag| SiteAddr {
        author,
        d_tag: d_tag.map(str::to_owned),
    })
    .collect();
    assert_eq!(content.retriable_library_addrs(), expected);
    content
        .library
        .lock()
        .unwrap()
        .retain(|entry| entry.d_tag.as_deref() == Some("ready"));
    assert!(content.retriable_library_addrs().is_empty());
    drop(content);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn retriable_library_parses_outside_both_locks() {
    let (content, dir) = fixture("parse-locks");
    let author = Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
        .unwrap()
        .public_key();
    *content.library.lock().unwrap() = vec![item(author, Some("site"), LibraryKind::Nsite)];
    // Decoder's real allocations must happen outside both mutexes. Warm all
    // initialization first, and observe only this thread, without competitors.
    drop(content.retriable_library_addrs());
    OUTSIDE_LOCK_ALLOCATIONS.with(|count| count.set(0));
    LOCK_CONTENT.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&content)));
    let result = content.retriable_library_addrs();
    LOCK_CONTENT.with(|slot| {
        slot.replace(None);
    });
    let outside = OUTSIDE_LOCK_ALLOCATIONS.with(Cell::get);
    println!("retry allocations outside both locks: {outside}");
    assert!(
        outside >= 2,
        "decoding must allocate outside library and sites; observed {outside}"
    );
    assert_eq!(
        result,
        vec![SiteAddr {
            author,
            d_tag: Some("site".to_owned())
        }]
    );
    drop(content);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn retriable_library_releases_library_before_holding_sites() {
    let (content, dir) = fixture("locks");
    let author = Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
        .unwrap()
        .public_key();
    *content.library.lock().unwrap() = vec![item(author, Some("site"), LibraryKind::Nsite)];
    LOCK_OBSERVATIONS.with(|observations| observations.set((0, 0)));
    LOCK_CONTENT.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&content)));
    let result = content.retriable_library_addrs();
    LOCK_CONTENT.with(|slot| {
        slot.replace(None);
    });
    let (seen, violations) = LOCK_OBSERVATIONS.with(Cell::get);
    println!("retry lock observations: sites-held={seen}, nested={violations}");
    assert!(
        seen > 0,
        "lock probe did not exercise the sites-locked filter"
    );
    assert_eq!(violations, 0, "library and sites locks were held together");
    assert_eq!(result.len(), 1);
    assert!(content.library.try_lock().is_ok());
    assert!(content.sites.try_lock().is_ok());
    drop(content);
    std::fs::remove_dir_all(dir).unwrap();
}
