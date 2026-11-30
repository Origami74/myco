//! Explicit routing doubles, NOT the real Neighbors implementation.
use nostr::{Event, Filter};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Mutex};

pub mod id {
    pub type NeighborhoodId = u8;
}
pub mod extensions {
    pub const NAPPLET_UPDATES: &str = "napplet-updates";
    pub const NSITE_UPDATES: &str = "nsite-updates";
}
#[path = "updates.rs"]
pub mod updates;

#[derive(Clone)]
pub struct Policy {
    pub get: bool,
}
impl Policy {
    pub fn gets(&self, _: &str) -> bool {
        self.get
    }
}
#[derive(Clone)]
pub struct Record {
    pub id: u8,
    pub policy: Policy,
    pub blob_read: bool,
}
impl Record {
    pub fn eligible(id: u8) -> Self {
        Self {
            id,
            policy: Policy { get: true },
            blob_read: true,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Records,
    Local(u8),
    Remote(u8),
    Write(u8),
    Kept(u8),
    Ask(u8),
}
#[derive(Default)]
pub struct State {
    pub local: HashMap<(u8, String), Vec<u8>>,
    pub remote: HashMap<(u8, String), Vec<u8>>,
    pub manifests: HashMap<u8, Vec<Event>>,
    pub remote_manifests: HashMap<u8, Vec<Event>>,
    pub calls: Vec<Call>,
}
pub struct Neighbors {
    pub records: Vec<Record>,
    pub state: Mutex<State>,
}
impl Neighbors {
    pub fn new(records: Vec<Record>) -> Self {
        Self {
            records,
            state: Mutex::new(State::default()),
        }
    }
    pub fn records(&self) -> Vec<Record> {
        self.state.lock().unwrap().calls.push(Call::Records);
        self.records.clone()
    }
    pub async fn link_blob(&self, n: u8, hash: &str) -> Option<Vec<u8>> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(Call::Local(n));
        if !self.records.iter().any(|r| r.id == n && r.blob_read) {
            return None;
        }
        state.local.get(&(n, hash.to_owned())).cloned()
    }
    pub async fn blob_from_links(&self, n: u8, hash: &str, peer: Option<&str>) -> Option<Vec<u8>> {
        assert!(peer.is_none(), "sources must not restrict the peer");
        let mut state = self.state.lock().unwrap();
        state.calls.push(Call::Remote(n));
        let key = (n, hash.to_owned());
        let bytes = state.remote.get(&key)?.clone();
        // Model the production boundary's hash validation and scoped persistence.
        if hex::encode(Sha256::digest(&bytes)) != hash {
            return None;
        }
        state.local.insert(key, bytes.clone());
        state.calls.push(Call::Write(n));
        Some(bytes)
    }
    pub async fn kept(&self, n: u8, _: &[Filter]) -> Vec<Event> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(Call::Kept(n));
        state.manifests.get(&n).cloned().unwrap_or_default()
    }
    pub async fn ask_links(&self, n: u8, _: &[Filter]) -> Vec<Event> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(Call::Ask(n));
        state.remote_manifests.get(&n).cloned().unwrap_or_default()
    }
}
