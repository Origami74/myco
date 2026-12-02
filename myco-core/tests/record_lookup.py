#!/usr/bin/env python3
"""Compile exact production lookup methods without Cargo's FIPS/runtime graph.

Usage: python3 myco-core/tests/record_lookup.py EVIDENCE_DIR [SOURCE_ROOT]
Requires rustc, cc and flock (RUSTC/CC overrides supported). Every compilation
uses the workspace-wide heavy-build lock; CARGO_BUILD_JOBS is forced to 1.

Extracts records/record/target/carries/resolve, Store::get/get_mut, Record,
Policy and Role verbatim, except serde attributes/derives. Record::clone is
instrumented field-for-field to count selected versus unrelated clones.
Neighbors/Store/Tokens retain only lookup fields; identity and address parsing
are deterministic fixtures, NOT validation of real token syntax or crypto.
No persistence, async runtime, IO, concurrent mutation or full crate typecheck
is exercised. Sibling host/data modules preserve Rust's real privacy boundary.
Brace counting is intentionally small and may need updating for future braces
in comments or string literals. Tests are explicitly run, not Cargo-discovered.
"""
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else Path(__file__).resolve().parents[2]
OUT = Path(sys.argv[1]).resolve()
OUT.mkdir(parents=True, exist_ok=True)
host = (ROOT / 'myco-core/src/neighbor/host.rs').read_text()
data = (ROOT / 'myco-core/src/neighbor/data.rs').read_text()
store = (ROOT / 'myco-core/src/neighbor/store.rs').read_text()


def item(source, marker):
    start = source.index(marker)
    end = source.index('{', start) + 1
    depth = 1
    while depth:
        depth += (source[end] == '{') - (source[end] == '}')
        end += 1
    return source[start:end]


def structure(marker, derives):
    text = item(store, marker)
    text = re.sub(r'^\s*#\[serde[^\n]*\]\n', '\n', text, flags=re.M)
    return '#[derive(' + derives + ')]\n' + text


record_source = host if 'pub(super) fn record(' in host else data
source = r'''
#![allow(dead_code)]
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::cell::RefCell;
type NeighborhoodId = u64;
type NappletIdentity = String;
#[derive(Debug, PartialEq)] enum NeighborError { NotFound }
#[derive(Debug, Clone, Default, PartialEq)] pub struct Offer {
    relay_read: bool, relay_write: bool, blob_read: bool,
}
thread_local! { static CLONES: RefCell<BTreeMap<u64, usize>> = RefCell::new(BTreeMap::new()); }
fn reset() { CLONES.with(|c| c.borrow_mut().clear()); }
fn counts() -> BTreeMap<u64, usize> { CLONES.with(|c| c.borrow().clone()) }
''' + '\n'.join([
    structure('pub struct Policy {', 'Debug, Clone, PartialEq, Eq'),
    item(store, 'impl Default for Policy {'),
    structure('pub enum Role {', 'Debug, Clone, Copy, PartialEq, Eq'),
    structure('pub struct Record {', 'Debug, PartialEq'),
    item(store, 'impl Record {'),
    item(store, 'pub fn default_offer('),
]) + r'''
impl Clone for Record {
    fn clone(&self) -> Self {
        CLONES.with(|c| *c.borrow_mut().entry(self.id).or_default() += 1);
        Self { id: self.id, name: self.name.clone(), auto_accept: self.auto_accept,
            role: self.role, policy: self.policy.clone(), offer: self.offer.clone(),
            muted: self.muted.clone() }
    }
}
#[derive(Default)] struct Tokens {
    neighborhoods: BTreeMap<String, NeighborhoodId>,
    peers: BTreeMap<String, (NeighborhoodId, String)>,
}
struct Store { neighborhoods: Vec<Record>, tokens: BTreeMap<String, Tokens> }
impl Store {
''' + item(store, 'pub fn get(') + '\n' + item(store, 'pub fn get_mut(') + r'''
}
fn napplet_key(n: &NappletIdentity) -> String { n.clone() }
mod address {
    pub struct Parsed { pub neighborhood: String, pub peer: Option<String> }
    pub fn parse(s: &str) -> Option<Parsed> {
        let s = s.strip_prefix("fixture:")?;
        let mut parts = s.split('/');
        Some(Parsed { neighborhood: parts.next()?.into(), peer: parts.next().map(str::to_owned) })
    }
}
mod host {
    use super::*;
    pub struct Neighbors { store: Mutex<Store> }
''' + item(host, 'pub struct Target {') + r'''
impl Neighbors {
''' + item(host, 'pub fn records(') + '\n' + item(host, 'pub fn resolve(') + ('\n' + item(record_source, 'pub(super) fn record(') if record_source == host else '') + r'''
}
pub fn fixture() -> Neighbors {
    let mut tokens = Tokens::default();
    tokens.neighborhoods.insert("mine".into(), 2);
    tokens.neighborhoods.insert("absent".into(), 99);
    tokens.peers.insert("peer".into(), (2, "peer-key".into()));
    tokens.peers.insert("wrong".into(), (1, "other-key".into()));
    Neighbors { store: Mutex::new(Store {
        neighborhoods: (1..=3).map(|id| Record::new(id, &format!("name-{id}"), id == 2)).collect(),
        tokens: BTreeMap::from([("owner".into(), tokens)]),
    }) }
}
pub fn mutate(n: &Neighbors) {
    let mut s = n.store.lock().unwrap();
    let r = s.get_mut(2).unwrap();
    r.name = "renamed".into(); r.policy.publish_hops = 7;
    r.muted.insert("author".into()); r.offer.blob_read = false;
}
pub fn remove(n: &Neighbors) { n.store.lock().unwrap().neighborhoods.retain(|r| r.id != 2); }
}
mod data {
use super::*;
use host::{Neighbors, Target};
impl Neighbors {
''' + item(data, 'fn target(') + '\n' + item(data, 'pub fn carries(') + ('\n' + item(record_source, 'pub(super) fn record(') if record_source == data else '') + r'''
}
// Tests reside in the data module just as production target callers do.
#[test]
fn unknown_and_removed_records_clone_nothing() {
    let n = host::fixture(); reset();
    assert_eq!(n.record(99), None);
    assert!(!n.carries(99));
    host::remove(&n);
    assert_eq!(n.record(2), None);
    assert!(!n.carries(2));
    assert!(counts().is_empty());
}
#[test]
fn mutations_are_fresh_and_returned_snapshots_are_owned() {
    let n = host::fixture();
    let old = n.record(2).unwrap();
    host::mutate(&n); reset();
    let current = n.record(2).unwrap();
    assert_eq!(current.name, "renamed");
    assert_eq!(current.policy.publish_hops, 7);
    assert!(current.muted.contains("author"));
    assert!(!current.offer.blob_read);
    assert_eq!(old.name, "name-2");
    assert_eq!(old.policy.publish_hops, 3);
    assert!(old.muted.is_empty());
    assert!(old.offer.blob_read);
    assert_eq!(counts(), BTreeMap::from([(2, 1)]));
    host::remove(&n);
    assert_eq!(current.name, "renamed");
}
#[test]
fn target_preserves_access_checks_without_clones_on_rejection() {
    let n = host::fixture(); reset();
    for (owner, addr) in [
        ("owner", "invalid"), ("stranger", "fixture:mine"),
        ("owner", "fixture:unknown"), ("owner", "fixture:absent"),
        ("owner", "fixture:mine/unknown"), ("owner", "fixture:mine/wrong"),
    ] {
        assert!(matches!(n.target(&owner.into(), addr), Err(NeighborError::NotFound)));
    }
    assert!(counts().is_empty());
    let (t, r) = n.target(&"owner".into(), "fixture:mine").unwrap();
    assert!(t.peer.is_none()); assert_eq!(r.id, 2);
    host::remove(&n); reset();
    assert!(matches!(n.target(&"owner".into(), "fixture:mine"), Err(NeighborError::NotFound)));
    assert!(counts().is_empty());
}
#[test]
fn bulk_records_and_carries_preserve_behavior() {
    let n = host::fixture(); reset();
    let records = n.records();
    assert_eq!(records.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert_eq!(counts(), BTreeMap::from([(1, 1), (2, 1), (3, 1)]));
    reset(); assert!(n.carries(2));
    assert_eq!(counts(), BTreeMap::from([(2, 1)]));
    assert_eq!(n.record(1).unwrap(), records[0]);
    assert_eq!(n.record(3).unwrap(), records[2]);
}
#[test]
fn target_clones_no_unrelated_records() {
    let n = host::fixture(); reset();
    let (t, r) = n.target(&"owner".into(), "fixture:mine/peer").unwrap();
    assert_eq!(t.neighborhood, 2);
    assert_eq!(t.peer.as_deref(), Some("peer-key"));
    assert_eq!(r.id, 2);
    assert_eq!(counts(), BTreeMap::from([(2, 1)]), "target must clone only its resolved record");
}
#[test]
fn selected_record_clones_no_unrelated_records() {
    let n = host::fixture(); reset();
    let r = n.record(2).unwrap();
    assert_eq!((r.id, r.name.as_str(), r.auto_accept), (2, "name-2", true));
    assert_eq!(counts(), BTreeMap::from([(2, 1)]), "single lookup must clone only the selected record");
}
}
'''
(OUT / 'harness.rs').write_text(source)
env = dict(os.environ, CARGO_BUILD_JOBS='1')
lock = env.get('MYCO_HEAVY_BUILD_LOCK', '/var/lib/hermes/workspace/.myco-heavy-build.lock')
subprocess.run(['flock', lock, env.get('RUSTC', 'rustc'), '--edition=2021', '--test',
                '-C', 'linker=' + env.get('CC', 'cc'), str(OUT / 'harness.rs'),
                '-o', str(OUT / 'tests')], check=True, env=env)
sys.exit(subprocess.run([str(OUT / 'tests'), '--nocapture', '--test-threads=1'], env=env).returncode)
