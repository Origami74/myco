#!/usr/bin/env python3
"""Small exact-source regression, when the full workspace's FIPS is unavailable.
Extracts production Link/Shared/Ephemeral and directory methods verbatim (only
serde attributes/derives removed). Event is an unused unit dependency shim;
payload allocation is measured on the real Shared.name String. Store/liveness
fixtures replace unrelated IO/runtime infrastructure, not directory algorithms.
Run explicitly (not discovered by cargo test):
  python3 myco-core/tests/link_directory.py EVIDENCE_DIR
Requires Python, rustc, a C linker and flock. Set RUSTC/CC when not in PATH.
Set MYCO_HEAVY_BUILD_LOCK to a common path to serialize across output directories;
otherwise compilation/tests share only EVIDENCE_DIR/heavy-build.lock.
Extraction counts braces, so future braces in strings/comments may require an update.
"""
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else Path(__file__).resolve().parents[2]
OUT = Path(sys.argv[1]).resolve()
OUT.mkdir(parents=True, exist_ok=True)
link = (ROOT / 'myco-core/src/neighbor/link.rs').read_text()
host = (ROOT / 'myco-core/src/neighbor/host.rs').read_text()

def item(source, marker):
    start = source.index(marker)
    opening = source.index('{', start)
    depth = 1
    end = opening + 1
    while depth:
        depth += (source[end] == '{') - (source[end] == '}')
        end += 1
    return source[start:end]

def structure(name):
    text = item(link, 'pub struct ' + name + ' {')
    text = re.sub(r'^\s*#\[serde[^\n]*\]\n', '\n', text, flags=re.M)
    return '#[derive(Clone, PartialEq)]\n' + text

methods = '\n'.join(item(link, 'pub fn ' + name + '(') for name in
                    ['all', 'carrying', 'reachable', 'last_direct'])
if 'pub struct DirectoryPeer {' in link:
    methods += '\n' + item(link, 'pub fn directory_peers(')
    projection = item(link, 'pub struct DirectoryPeer {')
else:
    projection = ''
source = r'''
#![allow(dead_code)]
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Instant, Duration};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
struct Counting;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static BYTES: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ACTIVE.load(Ordering::Relaxed) { BYTES.fetch_add(l.size(), Ordering::Relaxed); }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) { System.dealloc(p, l) }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if ACTIVE.load(Ordering::Relaxed) { BYTES.fetch_add(n, Ordering::Relaxed); }
        System.realloc(p,l,n)
    }
}
#[global_allocator] static ALLOC: Counting = Counting;
type NeighborhoodId = u64;
type Event = ();
mod nearby {
    #[derive(Clone, Copy)] pub enum Reach { Lan, Ble }
    impl Reach { pub fn link_class(self) -> String {
        match self { Self::Lan => "lan", Self::Ble => "ble" }.into()
    }}
}
mod link {
use super::*;
''' + '\n'.join(structure(n) for n in ['Link', 'Shared', 'Ephemeral']) + '\n' + projection + r'''
struct Saved { links: Vec<Link> }
// Liveness locks assert the saved mutex is free before acquiring their own.
// The extracted production methods themselves remain unchanged.
struct CheckedMutex<T> { inner: Mutex<T>, saved: Arc<Mutex<Saved>> }
impl<T> CheckedMutex<T> {
    fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, T>> {
        assert!(self.saved.try_lock().is_ok(), "liveness queried under saved mutex");
        self.inner.lock()
    }
}
pub struct Links {
    saved: Arc<Mutex<Saved>>,
    seen: CheckedMutex<BTreeMap<String, Instant>>,
    direct: CheckedMutex<BTreeMap<String, (Instant, nearby::Reach)>>,
}
const REACHABLE_FOR: Duration = Duration::from_secs(120);
impl Links {
''' + methods + r'''
}
pub fn fixture(payload: usize) -> Links {
    let mut links = Vec::new();
    // Matching and excluded links both contain irrelevant pending payload.
    for (id, n, peer, name, ephemeral) in [
        ("z", 1, "duplicate", Some("Zed"), false),
        ("a", 2, "excluded", None, true),
        ("m", 1, "duplicate", None, true),
        ("b", 1, "third", Some("Bee"), true),
    ] {
        links.push(Link { id: id.into(), secret: "secret".into(), peer: peer.into(),
            neighborhoods: BTreeSet::from([n]), peer_offer: None,
            name: name.map(str::to_owned), created: 0,
            pending: vec![Shared { id: 9, name: "x".repeat(payload) }],
            ephemeral: ephemeral.then(|| Ephemeral { device: "device".into() }),
        });
    }
    let saved = Arc::new(Mutex::new(Saved { links }));
    Links {
        seen: CheckedMutex { saved: saved.clone(), inner: Mutex::new(BTreeMap::from([
            ("z".into(), Instant::now()),
            ("m".into(), Instant::now() - Duration::from_secs(121))])) },
        direct: CheckedMutex { saved: saved.clone(), inner: Mutex::new(BTreeMap::from([
            ("z".into(), (Instant::now(), nearby::Reach::Lan)),
            ("m".into(), (Instant::now(), nearby::Reach::Ble))])) },
        saved,
    }
}
}
struct Record { id: u64 }
#[derive(Debug, PartialEq)] struct PeerView {
    key: String, name: Option<String>, reachable: bool, link: Option<String>,
}
trait PeerDirectory { fn peers(&self, n: &Record) -> Vec<PeerView>; }
''' + 'pub struct LinkPeers(pub Option<Arc<link::Links>>);\n' + item(host, 'impl PeerDirectory for LinkPeers {') + r'''
fn measured(payload: usize) -> (Vec<PeerView>, usize) {
    let links = Arc::new(link::fixture(payload));
    let directory = LinkPeers(Some(links));
    BYTES.store(0, Ordering::Relaxed);
    ACTIVE.store(true, Ordering::Relaxed);
    let result = directory.peers(&Record { id: 1 });
    ACTIVE.store(false, Ordering::Relaxed);
    (result, BYTES.load(Ordering::Relaxed))
}
#[test]
fn directory_allocation_ignores_pending_payload() {
    let (small, small_bytes) = measured(1);
    let (large, large_bytes) = measured(256 * 1024);
    assert_eq!(small, large);
    println!("small={small_bytes} large={large_bytes} bytes");
    assert!(large_bytes <= small_bytes + 1024,
        "directory copied irrelevant pending payload: small={small_bytes} large={large_bytes}");
}
#[test]
fn directory_preserves_order_duplicates_names_and_liveness() {
    let (actual, _) = measured(1);
    assert_eq!(actual, vec![
        PeerView { key: "duplicate".into(), name: Some("Zed".into()), reachable: true, link: None },
        PeerView { key: "duplicate".into(), name: None, reachable: false, link: Some("ble".into()) },
        PeerView { key: "third".into(), name: Some("Bee".into()), reachable: false, link: None },
    ]);
    assert!(LinkPeers(None).peers(&Record { id: 1 }).is_empty());
    let links = Arc::new(link::fixture(1));
    assert!(LinkPeers(Some(links)).peers(&Record { id: 99 }).is_empty());
}
'''
(OUT / 'harness.rs').write_text(source)
rustc = os.environ.get('RUSTC', 'rustc')
lock = os.environ.get('MYCO_HEAVY_BUILD_LOCK', str(OUT / 'heavy-build.lock'))
subprocess.run(['flock', lock, rustc, '--edition=2021', '--test', '-C', 'linker=' + os.environ.get('CC', 'cc'), str(OUT / 'harness.rs'), '-o', str(OUT / 'tests')], check=True)
sys.exit(subprocess.run(['flock', lock, str(OUT / 'tests'), '--nocapture', '--test-threads=1']).returncode)
