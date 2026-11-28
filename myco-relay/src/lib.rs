//! `myco-relay` — a generic embedded **Nostr relay**: a NIP-01 event store
//! implementing `nsite-deck`'s [`RelayBackend`] seam. See
//! `docs/design/nsite/nsite-layer.md` §2.1.
//!
//! This crate holds no Myco concepts — no mesh, no ttl, no neighborhoods. The
//! WebSocket front door that applies those is `myco-core::mesh_relay`, which
//! keeps this store swappable for any other NIP-01 relay
//! (`reference/thinning-custom-relay.md`).
//!
//! Every stored event lives in one place:
//!
//! - Manifests, a user's replaceable kinds, notes a napplet published or
//!   kept, chat — live in an **LMDB** database
//!   ([`nostr_lmdb`], rust-nostr's store). It indexes by id, kind, author,
//!   `d` tag, tags and time, so a query is an index walk rather than a scan
//!   of everything held; it applies NIP-01 replaceable / addressable
//!   semantics and NIP-09 deletions itself; and it is an mmap, so a read is a
//!   page-cache hit and an idle store costs nothing. Every write is one small
//!   ACID transaction — never a rewrite of the whole set, which is what the
//!   JSON file this replaced did on every event.
//! - **Expiring** events (a NIP-40 `expiration` tag — chat) are stored like any other and
//!   deleted by [`RelayStore::sweep_expired`] once their time is up; they are
//!   never served past it. Their ids and expiries are tracked in a small
//!   append-only log beside the database (`expiring.log`), because LMDB does
//!   not index a multi-letter tag.
//!
//! Ephemeral kinds (20000–29999) are stored by neither, as NIP-01 says; the
//! front door still delivers them live.
//!
//! [`RelayBackend`]: nsite_deck::seams::RelayBackend

use std::collections::{BTreeSet, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::FutureExt;
use nostr::filter::MatchEventOptions;
use nostr::{Event, Filter};
use nostr_database::{NostrDatabase, SaveEventStatus};
use nostr_lmdb::NostrLMDB;
use nsite_deck::seams::{AdminBackend, RelayBackend};

/// The LMDB map size: an upper bound on the file, reserved as address space
/// and grown as sparse pages, not allocated. 1 GiB is far beyond what a
/// phone's relay should hold and small enough that a 64-bit Android process
/// reserves it without complaint.
#[cfg(target_pointer_width = "64")]
const MAP_SIZE: usize = 1024 * 1024 * 1024;
/// A 32-bit process (armeabi-v7a, common on Android TV) has ~3 GiB of address
/// space shared with the runtime, so the reservation shrinks to 256 MiB.
#[cfg(not(target_pointer_width = "64"))]
const MAP_SIZE: usize = 256 * 1024 * 1024;

/// The JSON file the store persisted to before LMDB. Read once and renamed
/// aside on the first open that finds it; never written again.
const LEGACY_FILE: &str = "events.json";

/// Ids of stored events that carry a NIP-40 expiry, one `"<expiry> <hex id>"`
/// line each: appended on admit, rewritten by the sweep.
const EXPIRING_LOG: &str = "expiring.log";

/// An embedded NIP-01 event store over LMDB. See the crate docs.
pub struct RelayStore {
    /// Durable events. `None` only for a store that failed to open, which
    /// `open` refuses to construct — so always present in practice; the
    /// `Option` is what lets `Drop` on a test store remove its directory.
    db: NostrLMDB,
    /// Where the LMDB lives, for `wipe` and diagnostics.
    dir: PathBuf,
    /// Stored events that expire, as `(expiry, id)`, for the sweep.
    /// Mirrored to [`EXPIRING_LOG`].
    expiring: Mutex<BTreeSet<(u64, [u8; 32])>>,
    /// Events read from a pre-LMDB `events.json`, waiting to be saved on the
    /// first async call. `open` is synchronous and the LMDB save is not, so
    /// the file is read there and drained here; it is moved aside once
    /// everything in it is in the database.
    pending_legacy: Mutex<Vec<Event>>,
    /// Set once the legacy migration has run. Every async entry point waits
    /// on it, so a second caller arriving while the first is still saving
    /// sees the migrated store, not a half-empty one.
    legacy_flushed: tokio::sync::OnceCell<()>,
    /// A store made by [`RelayStore::in_memory`] removes its directory when
    /// dropped: it exists to be as good as no persistence for tests.
    scratch: bool,
}

impl RelayStore {
    /// A throwaway store — for tests. LMDB has no memory-only mode, so this is
    /// a fresh directory under the temp dir, removed when the store drops.
    pub fn in_memory() -> Self {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "myco-relay-scratch-{}-{}-{n}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut store = Self::open(&dir).expect("open a scratch relay store");
        store.scratch = true;
        store
    }

    /// Open the store under `dir`: the LMDB at `<dir>/lmdb`, and any events a
    /// pre-LMDB build left in `<dir>/events.json` migrated in on the way.
    pub fn open(dir: impl AsRef<Path>) -> anyhow::Result<Self> {
        Self::open_with_map_size(dir, MAP_SIZE)
    }

    /// [`RelayStore::open`] with an explicit LMDB map size — the production
    /// path with `MAP_SIZE`; tests shrink it to make a save fail.
    pub fn open_with_map_size(dir: impl AsRef<Path>, map_size: usize) -> anyhow::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let lmdb_dir = dir.join("lmdb");
        std::fs::create_dir_all(&lmdb_dir)?;
        let db = NostrLMDB::builder(&lmdb_dir)
            .map_size(map_size)
            .build()
            .map_err(|e| anyhow::anyhow!("open relay store at {}: {e}", lmdb_dir.display()))?;
        let pending_legacy = read_legacy_file(&dir.join(LEGACY_FILE));
        let expiring = read_expiring_log(&dir.join(EXPIRING_LOG));
        Ok(Self {
            db,
            dir,
            expiring: Mutex::new(expiring),
            pending_legacy: Mutex::new(pending_legacy),
            legacy_flushed: tokio::sync::OnceCell::new(),
            scratch: false,
        })
    }

    /// Save whatever `open` read from a pre-LMDB `events.json`, then move the
    /// file aside so it is read once. Runs at the start of every async entry
    /// point; the first caller does the work and every concurrent one waits
    /// for it, so nobody queries LMDB before the saves have landed.
    ///
    /// The file is moved aside only when **every** event is accounted for. A
    /// save that succeeded or was rejected (a duplicate, a superseded
    /// replaceable) has nothing left to keep; one that errored — LMDB is
    /// full, an I/O failure, a batch that failed with it — is written back to
    /// `events.json` so the next launch retries it. Renaming regardless used
    /// to lose every pinned nsite's manifest to a single failed batch.
    async fn flush_legacy(&self) {
        self.legacy_flushed
            .get_or_init(|| async {
                let pending = std::mem::take(&mut *self.pending_legacy.lock().unwrap());
                if pending.is_empty() {
                    return;
                }
                let total = pending.len();
                let mut moved = 0usize;
                let mut failed: Vec<Event> = Vec::new();
                for event in pending {
                    match self.db.save_event(&event).await {
                        Ok(SaveEventStatus::Success) => moved += 1,
                        Ok(SaveEventStatus::Rejected(_)) => {}
                        Err(e) => {
                            tracing::warn!(error = %e, id = %event.id, "relay store: legacy event did not save");
                            failed.push(event);
                        }
                    }
                }
                let path = self.dir.join(LEGACY_FILE);
                if failed.is_empty() {
                    if let Err(e) = std::fs::rename(&path, path.with_extension("json.migrated")) {
                        tracing::warn!(error = %e, "relay store: migrated events.json but could not move it aside");
                    }
                    tracing::info!(moved, total, "relay store: migrated legacy events.json into LMDB");
                } else {
                    tracing::warn!(
                        moved,
                        failed = failed.len(),
                        total,
                        "relay store: some legacy events did not save; keeping them in events.json for the next launch"
                    );
                    if let Err(e) = write_legacy_file(&path, &failed) {
                        tracing::error!(error = %e, "relay store: could not write the failed legacy events back");
                    }
                }
            })
            .await;
    }

    /// Number of stored events (for diagnostics). Expired events count until
    /// the next sweep deletes them.
    pub fn count(&self) -> usize {
        let pending = self.pending_legacy.lock().unwrap().len();
        let durable = self
            .db
            .count(Filter::new())
            // The LMDB count is a read transaction with no await inside, so
            // the future is ready the moment it is made; `now_or_never` is a
            // poll, not a block.
            .now_or_never()
            .and_then(|r| r.ok())
            .unwrap_or(0);
        durable + pending
    }

    /// Delete every event past its NIP-40 expiry and rewrite the log with what
    /// is left. Returns how many were deleted. Ids whose delete failed stay
    /// in the log for the next sweep.
    pub async fn sweep_expired(&self) -> usize {
        self.flush_legacy().await;
        let now = now_secs();
        let due: Vec<(u64, [u8; 32])> = self
            .expiring
            .lock()
            .unwrap()
            .range(..(now + 1, [0u8; 32]))
            .copied()
            .collect();
        if due.is_empty() {
            return 0;
        }
        let mut swept = 0usize;
        for chunk in due.chunks(256) {
            let ids = chunk
                .iter()
                .map(|(_, id)| nostr::EventId::from_byte_array(*id));
            match self.db.delete(Filter::new().ids(ids)).await {
                Ok(()) => {
                    let mut expiring = self.expiring.lock().unwrap();
                    for entry in chunk {
                        expiring.remove(entry);
                    }
                    swept += chunk.len();
                }
                Err(e) => {
                    tracing::warn!(error = %e, "relay store: expiry sweep could not delete");
                }
            }
        }
        if swept > 0 {
            self.rewrite_expiring_log();
        }
        swept
    }

    /// How many logged events are past their expiry and not yet swept.
    fn due(&self, now: u64) -> usize {
        self.expiring
            .lock()
            .unwrap()
            .range(..(now + 1, [0u8; 32]))
            .count()
    }

    /// Rewrite the log from the set. The file is written **under the lock**,
    /// so an append racing the rewrite cannot land in the file being replaced
    /// and be lost with it. It is a few lines per live chat message.
    fn rewrite_expiring_log(&self) {
        let path = self.dir.join(EXPIRING_LOG);
        let tmp = path.with_extension("log.tmp");
        let expiring = self.expiring.lock().unwrap();
        let body: String = expiring
            .iter()
            .map(|(exp, id)| format!("{exp} {}\n", hex::encode(id)))
            .collect();
        if let Err(e) = std::fs::write(&tmp, body).and_then(|()| std::fs::rename(&tmp, &path)) {
            tracing::warn!(error = %e, "relay store: could not rewrite the expiry log");
        }
    }

    /// Record an expiring event in the set and append it to the log, under
    /// one lock (see [`RelayStore::rewrite_expiring_log`]).
    fn note_expiring(&self, exp: u64, id: [u8; 32]) {
        let mut expiring = self.expiring.lock().unwrap();
        if !expiring.insert((exp, id)) {
            return;
        }
        let line = format!("{exp} {}\n", hex::encode(id));
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(EXPIRING_LOG))
            .and_then(|mut f| f.write_all(line.as_bytes()));
        if let Err(e) = appended {
            tracing::warn!(error = %e, "relay store: could not log an expiring event");
        }
    }

    /// Drop every stored event whose id is **not** in `keep`. Used by the
    /// selective cache wipe to retain the events backing pinned apps while
    /// clearing everything else (chat included).
    pub async fn retain_events(&self, keep: &HashSet<[u8; 32]>) {
        self.flush_legacy().await;
        self.expiring
            .lock()
            .unwrap()
            .retain(|(_, id)| keep.contains(id));
        self.rewrite_expiring_log();
        // Retention only needs IDs; do not materialize every event's content
        // and tags just to discard them while selecting deletions.
        let all = match self.db.negentropy_items(Filter::new()).await {
            Ok(items) => items,
            Err(e) => {
                tracing::error!(error = %e, "relay store: retain could not list events");
                return;
            }
        };
        let drop: Vec<nostr::EventId> = all
            .into_iter()
            .filter(|(id, _)| !keep.contains(&id.to_bytes()))
            .map(|(id, _)| id)
            .collect();
        if drop.is_empty() {
            return;
        }
        // Deleting by id filter; chunked so one filter never carries thousands
        // of ids.
        for chunk in drop.chunks(256) {
            if let Err(e) = self
                .db
                .delete(Filter::new().ids(chunk.iter().copied()))
                .await
            {
                tracing::error!(error = %e, "relay store: retain could not delete");
            }
        }
    }

    /// Store an event, reporting whether it was **new** to this store — `false`
    /// for a duplicate id, an event already superseded in its replaceable slot,
    /// one already expired, or an ephemeral kind (delivered, never stored).
    ///
    /// This answer describes *this store*, and nothing else should be built on
    /// it. In particular it is not a mesh loop-guard: an id GC'd at NIP-40 expiry
    /// looks new again on a later pull, so mesh novelty is the proxy's own
    /// seen-set instead (`reference/thinning-custom-relay.md`, D2). The
    /// [`RelayBackend`] seam therefore does not expose it — an arbitrary NIP-01
    /// relay could not answer it anyway.
    pub async fn admit_event(&self, event: Event) -> anyhow::Result<bool> {
        self.flush_legacy().await;
        let now = now_secs();
        if is_expired(&event, now) || event.kind.is_ephemeral() {
            return Ok(false);
        }
        // Logged **before** the save: a kill between the two then leaves an
        // id in the log for an event that never landed — harmless, the sweep's
        // delete finds nothing — rather than an event on disk the sweep never
        // hears of.
        if let Some(exp) = expiration(&event) {
            self.note_expiring(exp, event.id.to_bytes());
        }
        match self
            .db
            .save_event(&event)
            .await
            .map_err(|e| anyhow::anyhow!("relay store: save failed: {e}"))?
        {
            SaveEventStatus::Success => Ok(true),
            SaveEventStatus::Rejected(_) => Ok(false),
        }
    }
}

impl Drop for RelayStore {
    fn drop(&mut self) {
        if self.scratch {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// The still-live, storable events of a pre-LMDB `events.json`, or nothing.
/// A file that will not parse is left where it is and logged.
fn read_legacy_file(path: &Path) -> Vec<Event> {
    if !path.is_file() {
        return Vec::new();
    }
    let events: Vec<Event> = match std::fs::read(path)
        .map_err(anyhow::Error::from)
        .and_then(|raw| serde_json::from_slice(&raw).map_err(anyhow::Error::from))
    {
        Ok(events) => events,
        Err(e) => {
            tracing::warn!(error = %e, "relay store: cannot read legacy events.json; leaving it");
            return Vec::new();
        }
    };
    let now = now_secs();
    events
        .into_iter()
        .filter(|e| !is_expired(e, now) && !e.kind.is_ephemeral())
        .collect()
}

/// Write `events` back to the legacy file atomically (temp + rename), so a
/// kill mid-write leaves the previous file, not a truncated one.
fn write_legacy_file(path: &Path, events: &[Event]) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(events)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The `(expiry, id)` pairs a previous run logged. Duplicates and ids since
/// deleted are harmless: the sweep's delete of a missing id is a no-op.
fn read_expiring_log(path: &Path) -> BTreeSet<(u64, [u8; 32])> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    raw.lines()
        .filter_map(|line| {
            let (exp, id) = line.split_once(' ')?;
            let mut key = [0u8; 32];
            hex::decode_to_slice(id.trim(), &mut key).ok()?;
            Some((exp.parse().ok()?, key))
        })
        .collect()
}

/// The NIP-40 `expiration` tag value (a unix timestamp), if present. Public so
/// the proxy in front can size its seen-set to how long an event can still be
/// circulating.
pub fn expiration(event: &Event) -> Option<u64> {
    event.tags.iter().find_map(|t| {
        let s = t.as_slice();
        (s.first().map(String::as_str) == Some("expiration"))
            .then(|| s.get(1).and_then(|v| v.parse::<u64>().ok()))
            .flatten()
    })
}

/// Whether an event has passed its NIP-40 expiry. Events with no `expiration` tag
/// (manifests) never expire.
pub fn is_expired(event: &Event, now: u64) -> bool {
    expiration(event).is_some_and(|exp| exp <= now)
}

/// Does an event satisfy a NIP-01 filter? Used by the WebSocket front door
/// for live-subscription matching.
pub fn matches_filter(event: &Event, filter: &Filter) -> bool {
    filter.match_event(event, MatchEventOptions::new())
}

#[async_trait]
impl RelayBackend for RelayStore {
    async fn publish(&self, event: Event) -> anyhow::Result<()> {
        self.admit_event(event).await.map(|_| ())
    }

    async fn query(&self, filters: &[Filter]) -> anyhow::Result<Vec<Event>> {
        self.flush_legacy().await;
        let now = now_secs();
        // Expired but not yet swept events are skipped below; ask for that
        // many more, so they cannot take a live event's place under a `limit`.
        // Reads stay reads — deleting is the sweep's job, on its timer.
        let due = self.due(now);
        let mut out: Vec<Event> = Vec::new();
        let mut seen: HashSet<[u8; 32]> = HashSet::new();
        // Several filters are an any-match, as a multi-filter REQ is: each is
        // run against the index on its own (with its own limit), and the
        // results are merged by id.
        for filter in filters {
            let mut filter = filter.clone();
            if let (Some(limit), true) = (filter.limit, due > 0) {
                filter.limit = Some(limit + due);
            }
            let durable = self
                .db
                .query(filter)
                .await
                .map_err(|e| anyhow::anyhow!("relay store: query failed: {e}"))?;
            for event in durable {
                // Past its expiry but not yet swept: stored, never served.
                if is_expired(&event, now) {
                    continue;
                }
                if seen.insert(event.id.to_bytes()) {
                    out.push(event);
                }
            }
        }
        out.sort_by_key(|e| std::cmp::Reverse(e.created_at));
        // Each filter's limit is its own (NIP-01); each was run with it above,
        // and the expired over-fetch is trimmed back here.
        nsite_deck::cap_per_filter(&mut out, filters);
        Ok(out)
    }
}

#[async_trait]
impl AdminBackend for RelayStore {
    async fn wipe(&self) -> anyhow::Result<()> {
        self.pending_legacy.lock().unwrap().clear();
        let _ = std::fs::remove_file(self.dir.join(LEGACY_FILE));
        self.expiring.lock().unwrap().clear();
        let _ = std::fs::remove_file(self.dir.join(EXPIRING_LOG));
        self.db
            .wipe()
            .await
            .map_err(|e| anyhow::anyhow!("relay store: wipe failed: {e}"))
    }
}

/// Seconds since the Unix epoch.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use nsite_deck::model::{KIND_NAMED, KIND_ROOT};
    use nsite_deck::testing::build_test_site_with_keys;

    fn tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("myco-relay-test-{}-{}", std::process::id(), tag))
    }

    /// Build a signed kind-9 chat event with a room `d` tag and an optional
    /// `expiration` (absolute unix ts).
    fn chat_event(keys: &Keys, room: &str, content: &str, expiration: Option<u64>) -> Event {
        let mut tags = vec![Tag::identifier(room.to_string())];
        if let Some(exp) = expiration {
            tags.push(Tag::parse(["expiration", &exp.to_string()]).unwrap());
        }
        EventBuilder::new(Kind::from(9u16), content)
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign chat event")
    }

    #[tokio::test]
    async fn stores_and_gets_root_and_named() {
        let store = RelayStore::in_memory();
        let keys = Keys::generate();

        let root = build_test_site_with_keys(&keys, &[("/index.html", b"r")], None, None);
        let named = build_test_site_with_keys(&keys, &[("/index.html", b"n")], Some("blog"), None);

        assert!(store.admit_event(root.manifest.clone()).await.unwrap());
        assert!(store.admit_event(named.manifest.clone()).await.unwrap());

        let got_root =
            nsite_deck::seams::newest_in_slot(&store, KIND_ROOT, &keys.public_key(), None)
                .await
                .unwrap();
        let got_named =
            nsite_deck::seams::newest_in_slot(&store, KIND_NAMED, &keys.public_key(), Some("blog"))
                .await
                .unwrap();
        assert_eq!(got_root.map(|e| e.id), Some(root.manifest.id));
        assert_eq!(got_named.map(|e| e.id), Some(named.manifest.id));
        assert_eq!(store.count(), 2);
    }

    #[tokio::test]
    async fn regular_kinds_are_kept_by_id_not_replaced() {
        // Two chat messages from the same author must both survive (a manifest in
        // the same slot would replace — chat must not).
        let store = RelayStore::in_memory();
        let keys = Keys::generate();

        let m1 = chat_event(&keys, "mesh", "hello", None);
        let m2 = chat_event(&keys, "mesh", "world", None);
        assert!(store.admit_event(m1.clone()).await.unwrap());
        assert!(store.admit_event(m2.clone()).await.unwrap());

        let filter = Filter::new().kind(Kind::from(9u16)).identifier("mesh");
        let got = store.query(std::slice::from_ref(&filter)).await.unwrap();
        assert_eq!(got.len(), 2, "both chat messages retained");

        // Re-storing the same id is a no-op (dedup), not a second copy.
        assert!(!store.admit_event(m1).await.unwrap());
        assert_eq!(
            store
                .query(std::slice::from_ref(&filter))
                .await
                .unwrap()
                .len(),
            2
        );
    }

    /// The store answers the whole NIP-01 filter surface, not a hand-rolled
    /// subset of it.
    ///
    /// The old query took `{kinds, authors, #d, limit}` and silently ignored
    /// everything else, so a `since`/`until` window or an id lookup matched far
    /// more than the caller asked for. A backend swapped in behind this seam
    /// would have honoured them, so the two would have disagreed.
    #[tokio::test]
    async fn the_full_filter_surface_is_honoured() {
        let store = RelayStore::in_memory();
        let keys = Keys::generate();

        let old = EventBuilder::new(Kind::from(9u16), "old")
            .custom_created_at(nostr::Timestamp::from(1_000))
            .sign_with_keys(&keys)
            .unwrap();
        let recent = EventBuilder::new(Kind::from(9u16), "recent")
            .custom_created_at(nostr::Timestamp::from(9_000))
            .sign_with_keys(&keys)
            .unwrap();
        store.admit_event(old.clone()).await.unwrap();
        store.admit_event(recent.clone()).await.unwrap();

        // A time window: previously ignored, so both would have come back.
        let windowed = store
            .query(&[Filter::new().since(nostr::Timestamp::from(5_000))])
            .await
            .unwrap();
        assert_eq!(windowed.len(), 1, "since must exclude the older event");
        assert_eq!(windowed[0].id, recent.id);

        // An id lookup, likewise.
        let by_id = store.query(&[Filter::new().id(old.id)]).await.unwrap();
        assert_eq!(by_id.len(), 1);
        assert_eq!(by_id[0].id, old.id);

        // Several filters are an any-match, the way a multi-filter REQ behaves.
        let either = store
            .query(&[
                Filter::new().id(old.id),
                Filter::new().since(nostr::Timestamp::from(5_000)),
            ])
            .await
            .unwrap();
        assert_eq!(either.len(), 2);
    }

    #[tokio::test]
    async fn expired_events_are_dropped_and_not_served() {
        let store = RelayStore::in_memory();
        let keys = Keys::generate();
        let now = now_secs();

        let live = chat_event(&keys, "mesh", "fresh", Some(now + 600));
        let dead = chat_event(&keys, "mesh", "stale", Some(now.saturating_sub(10)));

        assert!(store.admit_event(live.clone()).await.unwrap());
        assert!(
            !store.admit_event(dead).await.unwrap(),
            "an already-expired event is not stored"
        );

        let filter = Filter::new().kind(Kind::from(9u16));
        let got = store.query(std::slice::from_ref(&filter)).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, live.id);
    }

    /// Expiring events are stored like any other, survive a reopen, and the
    /// sweep deletes them once due — the log carries the expiry across.
    #[tokio::test]
    async fn expiring_events_persist_until_swept() {
        let dir = tmp("persist-expiring");
        let _ = std::fs::remove_dir_all(&dir);
        let keys = Keys::generate();
        let site = build_test_site_with_keys(&keys, &[("/index.html", b"x")], None, None);
        let now = now_secs();

        {
            let store = RelayStore::open(&dir).unwrap();
            store.admit_event(site.manifest.clone()).await.unwrap();
            store
                // Three seconds out, not one: a slow machine must not reach
                // the expiry before the event is even stored.
                .admit_event(chat_event(&keys, "mesh", "soon", Some(now + 3)))
                .await
                .unwrap();
            store
                .admit_event(chat_event(&keys, "mesh", "later", Some(now + 600)))
                .await
                .unwrap();
            assert_eq!(store.count(), 3);
        }
        let store = RelayStore::open(&dir).unwrap();
        assert_eq!(store.count(), 3, "expiring events did not survive reopen");
        tokio::time::sleep(std::time::Duration::from_millis(4_100)).await;
        let chat = Filter::new().kind(Kind::from(9u16));
        assert_eq!(
            store
                .query(std::slice::from_ref(&chat))
                .await
                .unwrap()
                .len(),
            1,
            "an expired event was served"
        );
        // Reads do not delete; the sweep does, on its timer.
        assert_eq!(store.count(), 3);
        assert_eq!(store.sweep_expired().await, 1);
        assert_eq!(store.count(), 2);
        drop(store);
        let store = RelayStore::open(&dir).unwrap();
        assert_eq!(store.sweep_expired().await, 0, "the log kept a swept id");
        assert_eq!(store.count(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persists_across_reopen() {
        let dir = tmp("persist");
        let _ = std::fs::remove_dir_all(&dir);
        let keys = Keys::generate();
        let site = build_test_site_with_keys(&keys, &[("/index.html", b"x")], None, None);

        {
            let store = RelayStore::open(&dir).unwrap();
            store.admit_event(site.manifest.clone()).await.unwrap();
        }
        let store = RelayStore::open(&dir).unwrap();
        assert_eq!(store.count(), 1);
        let got = nsite_deck::seams::newest_in_slot(&store, KIND_ROOT, &keys.public_key(), None)
            .await
            .unwrap();
        assert_eq!(got.map(|e| e.id), Some(site.manifest.id));

        store.wipe().await.unwrap();
        assert_eq!(store.count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store written by a pre-LMDB build is brought in on the first open:
    /// its manifests are served, and the file is moved aside so it is read
    /// once.
    #[tokio::test]
    async fn a_legacy_events_json_is_migrated_once() {
        let dir = tmp("legacy-migrate");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keys = Keys::generate();
        let site = build_test_site_with_keys(&keys, &[("/index.html", b"x")], None, None);
        let expired = chat_event(&keys, "mesh", "old", Some(1));
        std::fs::write(
            dir.join(LEGACY_FILE),
            serde_json::to_vec(&vec![site.manifest.clone(), expired]).unwrap(),
        )
        .unwrap();

        let store = RelayStore::open(&dir).unwrap();
        assert_eq!(
            store.count(),
            1,
            "the manifest came across, the expired chat did not"
        );
        let got = nsite_deck::seams::newest_in_slot(&store, KIND_ROOT, &keys.public_key(), None)
            .await
            .unwrap();
        assert_eq!(got.map(|e| e.id), Some(site.manifest.id));
        assert_eq!(store.count(), 1, "counted twice across the migration");
        assert!(
            !dir.join(LEGACY_FILE).exists(),
            "the legacy file was left in place"
        );
        assert!(dir.join("events.json.migrated").exists());
        drop(store);

        // Reopening finds the LMDB, not the file — nothing to migrate again.
        let store = RelayStore::open(&dir).unwrap();
        assert_eq!(store.count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A legacy save that errors does not cost the event. With the LMDB map
    /// shrunk until it overflows, `events.json` stays in place holding what
    /// did not land, and the next open — with a map that fits — migrates the
    /// rest and moves the file aside.
    ///
    /// The "next open" happens in a second directory: heed keeps every
    /// environment this process opened in a global cache for the process's
    /// life (only `prepare_for_closing` releases it, and `nostr-lmdb` never
    /// calls it), so the same path cannot be reopened with a different map
    /// size. Carrying the kept file across is the same launch-after-failure
    /// path — the file is what survives, and the file is what is read.
    #[tokio::test]
    async fn a_failed_legacy_save_keeps_the_file() {
        let dir = tmp("legacy-failed-save");
        let next = tmp("legacy-failed-save-next-launch");
        for d in [&dir, &next] {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d).unwrap();
        }
        let keys = Keys::generate();
        // 300 notes of 8 KiB: 2.4 MiB against a 1 MiB map. Fewer, larger
        // notes rather than thousands of small ones — every save is its own
        // synced LMDB commit, and the point is the overflow, not the count.
        let body = "x".repeat(8 * 1024);
        let notes: Vec<Event> = (0..300)
            .map(|i| {
                EventBuilder::text_note(format!("{i}:{body}"))
                    .sign_with_keys(&keys)
                    .unwrap()
            })
            .collect();
        std::fs::write(dir.join(LEGACY_FILE), serde_json::to_vec(&notes).unwrap()).unwrap();

        let store = RelayStore::open_with_map_size(&dir, 1024 * 1024).unwrap();
        let landed = store.query(&[Filter::new()]).await.unwrap().len();
        assert!(
            landed < notes.len(),
            "the map was meant to overflow; every note saved"
        );
        assert!(
            landed > 0,
            "nothing saved at all; the map is not the failure"
        );
        assert!(
            dir.join(LEGACY_FILE).exists(),
            "events.json was moved aside with saves still failed"
        );
        assert!(!dir.join("events.json.migrated").exists());
        let kept = read_legacy_file(&dir.join(LEGACY_FILE));
        assert_eq!(
            kept.len() + landed,
            notes.len(),
            "the file does not hold exactly what failed"
        );
        drop(store);

        // The next launch, with a map that fits: what the file kept migrates,
        // and the file moves aside.
        std::fs::copy(dir.join(LEGACY_FILE), next.join(LEGACY_FILE)).unwrap();
        let store = RelayStore::open(&next).unwrap();
        let all = store.query(&[Filter::new()]).await.unwrap();
        assert_eq!(all.len(), kept.len(), "not every kept note came across");
        assert!(!next.join(LEGACY_FILE).exists());
        assert!(next.join("events.json.migrated").exists());
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&next);
    }

    /// Durable regular events — a napplet's note — persist across reopen now
    /// that the store is a database rather than a rewritten file, and a NIP-09
    /// deletion by the author removes one.
    #[tokio::test]
    async fn notes_persist_and_deletions_apply() {
        let dir = tmp("notes-persist");
        let _ = std::fs::remove_dir_all(&dir);
        let keys = Keys::generate();
        let note = EventBuilder::text_note("kept")
            .sign_with_keys(&keys)
            .unwrap();
        {
            let store = RelayStore::open(&dir).unwrap();
            assert!(store.admit_event(note.clone()).await.unwrap());
        }
        let store = RelayStore::open(&dir).unwrap();
        assert_eq!(store.count(), 1, "a durable note did not survive reopen");

        let deletion =
            EventBuilder::delete(nostr::nips::nip09::EventDeletionRequest::new().id(note.id))
                .sign_with_keys(&keys)
                .unwrap();
        store.admit_event(deletion).await.unwrap();
        let left = store.query(&[Filter::new().id(note.id)]).await.unwrap();
        assert!(left.is_empty(), "the author's deletion was not applied");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An ephemeral kind is neither stored nor an error: the front door still
    /// delivers it live, the store simply has nothing to keep.
    #[tokio::test]
    async fn ephemeral_kinds_are_not_stored() {
        let store = RelayStore::in_memory();
        let keys = Keys::generate();
        let ping = EventBuilder::new(Kind::from(20_666u16), "ding")
            .sign_with_keys(&keys)
            .unwrap();
        assert!(!store.admit_event(ping).await.unwrap());
        assert_eq!(store.count(), 0);
    }
}
