//! `myco-blossom` — a generic embedded **Blossom blob store**: a content-
//! addressed filesystem store keyed by sha256, implementing `nsite-deck`'s
//! [`BlobStore`] seam. See `docs/design/nsite/nsite-layer.md` §2.2.
//!
//! This is currently the **only** implementation of that seam, and the default.
//! A second one that reads through to an external Blossom server is planned but
//! **not built** (`reference/thinning-custom-relay.md`, D9); the read fast path
//! below is written on the assumption that this store owns its own directory,
//! and that assumption is what a shared store would break.
//!
//! Storage shape (matching the Go reference's `blobs/` dir): each blob is a file
//! named by its lowercase-hex sha256 under `root/`. Blobs are immutable and
//! self-authenticating — the hash *is* the identity — so the store verifies
//! `sha256(bytes) == name` **on write** and writes atomically (temp + rename).
//! Reads return the named file directly: the only way bytes enter is a verified
//! write, so re-hashing on every gateway request would be wasted work.
//!
//! A BUD-01 HTTP server (GET/PUT/HEAD) over any store is in [`server`]; Myco
//! itself serves its blobs on no port, so this crate is, for it, the store.
//!
//! [`BlobStore`]: nsite_deck::seams::BlobStore

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use async_trait::async_trait;
use nsite_deck::seams::BlobStore;
use sha2::{Digest, Sha256};

pub mod server;
mod verified_copy;
pub use verified_copy::VerifiedCopy;

/// A content-addressed blob store rooted at a directory.
pub struct FsBlobStore {
    root: PathBuf,
    /// Running `(count, bytes)` figures, so the app's once-a-second state poll
    /// (which holds the reducer lock) never walks the blob dir. See [`Stats`].
    stats: Arc<StatsCell>,
}

/// How many blobs a store holds and how many bytes they take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlobStats {
    pub count: usize,
    pub bytes: u64,
}

/// The figures behind [`FsBlobStore::try_stats`].
///
/// They are learned once by walking the directory (off the caller's thread,
/// unless a caller asks to wait) and from then on kept up to date by every
/// mutation: `put` of a new blob adds it, `remove` subtracts it, `wipe` and
/// `retain_blobs` set them outright from what they kept. A mutation that
/// lands while the walk runs is recorded in `pending` and folded in when it
/// ends, so the walk racing a sync does not count a blob twice or miss it.
///
/// The figures are diagnostics and may drift slightly: a `put` racing a
/// `wipe`/`retain_blobs`, or a file changed behind the store's back, is not
/// reflected until the next launch re-walks the directory.
#[derive(Default)]
struct Stats {
    known: Option<BlobStats>,
    scanning: bool,
    /// Bumped by `wipe`/`retain_blobs`: a walk that started before one of
    /// them is stale and its result is dropped.
    generation: u64,
    /// While a walk runs: each blob mutated meanwhile, and its size after the
    /// last mutation (`None` = removed).
    pending: HashMap<[u8; 32], Option<u64>>,
}

#[derive(Default)]
struct StatsCell {
    state: Mutex<Stats>,
    done: Condvar,
}

impl StatsCell {
    /// Learn the figures by walking `root`, unless they are already known; if
    /// a walk is already running, wait for it instead.
    fn scan(&self, root: &Path) {
        let generation = {
            let mut st = self.state.lock().unwrap();
            loop {
                if st.known.is_some() {
                    return;
                }
                if !st.scanning {
                    break;
                }
                st = self.done.wait(st).unwrap();
            }
            st.claim()
        };
        self.walk(root, generation);
    }

    /// The walk itself, claimed by [`Stats::claim`]. Runs without the lock.
    fn walk(&self, root: &Path, generation: u64) {
        let mut found: HashMap<[u8; 32], u64> = HashMap::new();
        if let Ok(rd) = std::fs::read_dir(root) {
            for entry in rd.filter_map(Result::ok).filter(is_blob_name) {
                if let Some(name) = entry.file_name().to_str() {
                    let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    if let Some(hash) = stats_key(name) {
                        found.insert(hash, len);
                    }
                }
            }
        }
        let mut st = self.state.lock().unwrap();
        st.scanning = false;
        let pending = std::mem::take(&mut st.pending);
        // A `wipe`/`retain_blobs` meanwhile already set the figures outright.
        if st.generation == generation && st.known.is_none() {
            for (hash, after) in pending {
                match after {
                    Some(len) => found.insert(hash, len),
                    None => found.remove(&hash),
                };
            }
            st.known = Some(BlobStats {
                count: found.len(),
                bytes: found.values().sum(),
            });
        }
        self.done.notify_all();
    }
}

impl Stats {
    /// Mark a walk as running; returns the generation it reads.
    fn claim(&mut self) -> u64 {
        self.scanning = true;
        self.pending.clear();
        self.generation
    }

    /// A blob that was not there is now stored with `len` bytes.
    fn added(&mut self, hash: &str, len: u64) {
        if let Some(k) = &mut self.known {
            k.count += 1;
            k.bytes += len;
        }
        if self.scanning {
            if let Some(hash) = stats_key(hash) {
                self.pending.insert(hash, Some(len));
            }
        }
    }

    /// A blob of `len` bytes is gone.
    fn removed(&mut self, hash: &str, len: u64) {
        if let Some(k) = &mut self.known {
            k.count = k.count.saturating_sub(1);
            k.bytes = k.bytes.saturating_sub(len);
        }
        if self.scanning {
            if let Some(hash) = stats_key(hash) {
                self.pending.insert(hash, None);
            }
        }
    }

    /// A bulk operation measured what is left: take that, outright.
    fn reset(&mut self, to: BlobStats) {
        self.known = Some(to);
        self.generation += 1;
        self.pending.clear();
    }
}

/// Compact, case-insensitive identity for the transient statistics maps.
/// Store paths and public hashes remain hex strings.
fn stats_key(hash: &str) -> Option<[u8; 32]> {
    let mut key = [0; 32];
    hex::decode_to_slice(hash, &mut key).ok()?;
    Some(key)
}

impl FsBlobStore {
    /// Open (creating if needed) a blob store rooted at `root`. Nothing is
    /// read here; the figures are learned on first ask.
    pub fn open(root: impl AsRef<Path>) -> anyhow::Result<Self> {
        let root = root.as_ref().to_path_buf();
        std::fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            stats: Arc::default(),
        })
    }

    /// Where the blob named `sha256_hex` lives, if that is a sha256: no other
    /// name can reach outside the store.
    fn blob_path(&self, sha256_hex: &str) -> Option<PathBuf> {
        is_sha256_hex(sha256_hex).then(|| self.root.join(sha256_hex.to_ascii_lowercase()))
    }

    /// Copy a blob to `dest`, verifying its hash with a fixed-size buffer.
    /// Blocking disk I/O: call off async workers. Only verified bytes replace
    /// the destination; missing or damaged blobs leave it untouched. Hash names
    /// must be 64 ASCII hex digits (case-insensitive).
    ///
    /// The destination directory must be app-controlled: exclusive temporary
    /// creation refuses existing files/symlinks, but cannot defend against a
    /// hostile process replacing directory entries during the copy. On Unix,
    /// the temporary and resulting file are owner-readable/writable only.
    /// Rename is atomic, not a guarantee of durability across power loss.
    pub fn copy_verified_to(&self, sha256_hex: &str, dest: &Path) -> anyhow::Result<VerifiedCopy> {
        let path = self
            .blob_path(sha256_hex)
            .ok_or_else(|| anyhow::anyhow!("not a sha256: {sha256_hex}"))?;
        verified_copy::copy(&path, &sha256_hex.to_ascii_lowercase(), dest)
    }

    /// Where precompressed variants live: `<root>/zstd/<sha256>`, each the
    /// zstd encoding of the blob of that name. The server hands one out only
    /// to a client that sends `Accept-Encoding: zstd`; the blob's name, and
    /// so its check, stays the hash of the decoded bytes.
    pub fn zstd_dir(&self) -> PathBuf {
        self.root.join(ZSTD_DIR)
    }

    fn zstd_path(&self, sha256_hex: &str) -> Option<PathBuf> {
        is_sha256_hex(sha256_hex).then(|| self.zstd_dir().join(sha256_hex.to_ascii_lowercase()))
    }

    /// Whether a zstd variant of this blob is stored.
    pub fn has_zstd(&self, sha256_hex: &str) -> bool {
        self.zstd_path(sha256_hex).is_some_and(|p| p.is_file())
    }

    /// Compress a stored blob into its zstd variant at `level` (1–22), unless
    /// one is there already. CPU-heavy for a large blob (seconds at level
    /// 19 for 25 MB): call it off the async workers. Returns the variant's
    /// size, or `None` when the blob itself is not stored.
    pub fn store_zstd(&self, sha256_hex: &str, level: i32) -> anyhow::Result<Option<u64>> {
        let (Some(dest), Some(path)) = (self.zstd_path(sha256_hex), self.blob_path(sha256_hex))
        else {
            return Ok(None);
        };
        let hash = sha256_hex.to_ascii_lowercase();
        if let Ok(meta) = std::fs::metadata(&dest) {
            return Ok(Some(meta.len()));
        }
        let Ok(src) = std::fs::File::open(path) else {
            return Ok(None);
        };
        std::fs::create_dir_all(self.zstd_dir())?;
        let tmp = self.zstd_dir().join(format!(
            ".tmp-{}-{}-{}",
            std::process::id(),
            ZSTD_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            hash
        ));
        let result = (|| -> anyhow::Result<u64> {
            let out = std::fs::File::create(&tmp)?;
            let mut encoder = zstd::stream::write::Encoder::new(out, level)?;
            std::io::copy(&mut std::io::BufReader::new(src), &mut encoder)?;
            encoder.finish()?.sync_all()?;
            std::fs::rename(&tmp, &dest)?;
            Ok(std::fs::metadata(&dest)?.len())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map(Some)
    }

    fn remove_zstd(&self, sha256_hex: &str) {
        if let Some(path) = self.zstd_path(sha256_hex) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The store's figures **without touching the disk** — safe under a lock
    /// the UI waits on. `None` until they are first known; the first call
    /// starts a background walk of the directory to learn them.
    pub fn try_stats(&self) -> Option<BlobStats> {
        let mut st = self.stats.state.lock().unwrap();
        if st.known.is_none() && !st.scanning {
            // Claimed under the lock, so one walk at most is ever running.
            let generation = st.claim();
            let cell = self.stats.clone();
            let root = self.root.clone();
            let spawned = std::thread::Builder::new()
                .name("blob-stats".into())
                .spawn(move || cell.walk(&root, generation));
            if spawned.is_err() {
                // Release the claim; the next ask tries again.
                st.scanning = false;
                tracing::warn!("blob store: could not start the stats walk");
            }
        }
        st.known
    }

    /// The store's figures, walking the directory (on this thread) if they are
    /// not known yet. Never call it where a slow disk would stall the UI —
    /// that is what [`FsBlobStore::try_stats`] is for.
    pub fn stats(&self) -> BlobStats {
        self.stats.scan(&self.root);
        self.stats.state.lock().unwrap().known.unwrap_or_default()
    }

    /// Number of stored blobs. May walk the directory: see [`FsBlobStore::stats`].
    pub fn count(&self) -> usize {
        self.stats().count
    }

    /// Total bytes on disk. May walk the directory: see [`FsBlobStore::stats`].
    pub fn total_bytes(&self) -> u64 {
        self.stats().bytes
    }

    /// Delete every blob whose hash is **not** in `keep`. Used by the selective
    /// cache wipe to retain the blobs backing pinned nsites while clearing the rest.
    /// `keep` holds lowercase-hex sha256 names (the manifest's `path -> hash` values).
    pub fn retain_blobs(&self, keep: &std::collections::HashSet<String>) {
        let mut left = BlobStats::default();
        if let Ok(rd) = std::fs::read_dir(&self.root) {
            for entry in rd.filter_map(Result::ok).filter(is_blob_name) {
                let kept = entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| keep.contains(name));
                if !kept && std::fs::remove_file(entry.path()).is_ok() {
                    if let Some(name) = entry.file_name().to_str() {
                        self.remove_zstd(name);
                    }
                    continue;
                }
                left.count += 1;
                left.bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        self.stats.state.lock().unwrap().reset(left);
    }

    /// Delete one blob. Returns whether it was there.
    pub fn remove(&self, sha256_hex: &str) -> bool {
        let Some(path) = self.blob_path(sha256_hex) else {
            return false;
        };
        let hash = sha256_hex.to_ascii_lowercase();
        // Under the stats lock, so the size read and the delete are one step
        // for the accounting (a racing `put` of the same hash cannot slip in).
        let mut st = self.stats.state.lock().unwrap();
        let tracked = st.known.is_some() || st.scanning;
        let len = if tracked {
            std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        let removed = std::fs::remove_file(&path).is_ok();
        if removed {
            st.removed(&hash, len);
        }
        self.remove_zstd(&hash);
        removed
    }

    /// Delete all blobs and compressed variants without first collecting an
    /// inventory or reading per-blob metadata. Also removes temporary files.
    /// This performs blocking I/O: async callers should use a blocking worker.
    pub fn wipe_sync(&self) -> anyhow::Result<()> {
        for entry in std::fs::read_dir(&self.root)?.filter_map(Result::ok) {
            let _ = std::fs::remove_file(entry.path());
        }
        let _ = std::fs::remove_dir_all(self.zstd_dir());
        self.stats.state.lock().unwrap().reset(BlobStats::default());
        Ok(())
    }

    /// Every stored blob as `(sha256 hex, bytes, modified)`, for a cache
    /// rebuilding its index from the directory.
    pub fn list(&self) -> Vec<(String, u64, std::time::SystemTime)> {
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        rd.filter_map(Result::ok)
            .filter(is_blob_name)
            .filter_map(|entry| {
                let meta = entry.metadata().ok()?;
                let name = entry.file_name().to_str()?.to_string();
                let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                Some((name, meta.len(), modified))
            })
            .collect()
    }
}

/// The subdirectory of a blob store's root holding zstd variants.
const ZSTD_DIR: &str = "zstd";

/// The largest window a decoded variant may use: 16 MiB.
const ZSTD_WINDOW_LOG_MAX: u32 = 24;

/// Tells concurrent variant writes of one blob apart.
static ZSTD_TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Decode a zstd body, refusing one that would decode to more than `max`
/// bytes — a peer's variant is untrusted until its output hashes right, and
/// a small body can expand without bound.
pub fn decode_zstd_bounded(encoded: &[u8], max: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut decoder = zstd::stream::read::Decoder::new(encoded).ok()?;
    // A frame may ask for a window up to 2^27 by default; cap it near what
    // the variants use (level 19 asks 2^23), so 18 hostile bytes can't make
    // the decoder reserve 128 MiB.
    decoder.window_log_max(ZSTD_WINDOW_LOG_MAX).ok()?;
    let mut out = Vec::new();
    decoder.take(max as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() <= max).then_some(out)
}

fn is_blob_name(entry: &std::fs::DirEntry) -> bool {
    // Blob files are 64-char lowercase hex; skip temp files (`.tmp-*`) and dirs.
    entry.file_name().to_str().is_some_and(is_sha256_hex)
}

fn is_sha256_hex(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[async_trait]
impl BlobStore for FsBlobStore {
    async fn has(&self, sha256_hex: &str) -> bool {
        self.blob_path(sha256_hex).is_some_and(|p| p.is_file())
    }

    async fn get(&self, sha256_hex: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(path) = self.blob_path(sha256_hex) else {
            return Ok(None);
        };
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn get_range(
        &self,
        sha256_hex: &str,
        offset: u64,
        length: u64,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        use std::io::{Read, Seek, SeekFrom};
        let end = offset
            .checked_add(length)
            .ok_or_else(|| anyhow::anyhow!("blob range overflow"))?;
        let length = usize::try_from(length)?;
        let Some(path) = self.blob_path(sha256_hex) else {
            return Ok(None);
        };
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // Use the opened inode, not a second pathname lookup: atomic replacement
        // or unlink cannot mix metadata from one immutable blob with another.
        if end > file.metadata()?.len() {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length)?;
        bytes.resize(length, 0);
        match file.read_exact(&mut bytes) {
            Ok(()) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// From the file's metadata: a size question must not cost a read of
    /// the whole blob, which is exactly what a caller with a cap asks it to
    /// avoid.
    async fn size(&self, sha256_hex: &str) -> anyhow::Result<Option<u64>> {
        let Some(path) = self.blob_path(sha256_hex) else {
            return Ok(None);
        };
        match std::fs::metadata(&path) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn put(&self, bytes: &[u8]) -> anyhow::Result<String> {
        let hash = sha256_hex(bytes);
        let dest = self.root.join(&hash);
        if dest.is_file() {
            return Ok(hash); // immutable + content-addressed → already stored
        }
        // Atomic write: a unique temp file (pid + hash) then rename into place.
        let tmp = self
            .root
            .join(format!(".tmp-{}-{}", std::process::id(), hash));
        std::fs::write(&tmp, bytes)?;
        // The existence check and the rename are one step for the accounting,
        // so two racing puts of the same new blob count it once.
        let mut st = self.stats.state.lock().unwrap();
        let existed = dest.is_file();
        std::fs::rename(&tmp, &dest)?;
        if !existed {
            st.added(&hash, bytes.len() as u64);
        }
        Ok(hash)
    }

    async fn wipe(&self) -> anyhow::Result<()> {
        self.wipe_sync()
    }
}

#[cfg(test)]
mod stats_tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    struct CountingAllocator;
    thread_local! {
        static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
    }

    // Count only allocations on the test's thread, not concurrent tests.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.with(|count| {
                if let Some(n) = count.get() {
                    count.set(Some(n + 1));
                }
            });
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    #[test]
    fn walk_reconciles_case_equivalent_pending_changes() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("myco-stats-{}-{unique}", std::process::id()));
        // Fail on a collision rather than deleting another run's directory.
        std::fs::create_dir(&dir).unwrap();
        let a = "ab".repeat(32);
        let b = "cd".repeat(32);
        let c = "ef".repeat(32);
        std::fs::write(dir.join(a.to_ascii_uppercase()), [0; 11]).unwrap();
        std::fs::write(dir.join(&a), [0; 11]).unwrap();
        std::fs::write(dir.join(&b), [0; 13]).unwrap();
        std::fs::write(dir.join(".tmp-incomplete"), [0; 100]).unwrap();
        std::fs::write(dir.join("z".repeat(64)), [0; 100]).unwrap();
        let cell = StatsCell::default();
        let generation = {
            let mut stats = cell.state.lock().unwrap();
            let generation = stats.claim();
            stats.added(&a.to_ascii_uppercase(), 17);
            stats.removed(&a, 17);
            stats.added(&a.to_ascii_uppercase(), 19);
            stats.removed(&b.to_ascii_uppercase(), 13);
            stats.added(&c, 23);
            generation
        };
        cell.walk(&dir, generation);
        let stats = cell.state.lock().unwrap();
        assert_eq!(
            stats.known,
            Some(BlobStats {
                count: 2,
                bytes: 42
            })
        );
        assert!(!stats.scanning);
        assert!(stats.pending.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bulk_reset_supersedes_an_inflight_walk() {
        let cell = StatsCell::default();
        let expected = BlobStats {
            count: 5,
            bytes: 77,
        };
        let generation = {
            let mut stats = cell.state.lock().unwrap();
            let generation = stats.claim();
            stats.added(&"ab".repeat(32), 19);
            stats.reset(expected);
            generation
        };
        cell.walk(Path::new("/nonexistent-myco-stats-reset"), generation);
        assert_eq!(cell.state.lock().unwrap().known, Some(expected));
        // Once known, scan must leave the figures alone even for a missing dir.
        cell.scan(Path::new("/nonexistent-myco-stats-reset"));
        assert_eq!(cell.state.lock().unwrap().known, Some(expected));
    }

    #[test]
    fn compact_keys_validate_hex_without_allocating() {
        let lower = "a1".repeat(32);
        let upper = lower.to_ascii_uppercase();
        ALLOCATIONS.with(|count| count.set(Some(0)));
        let a = stats_key(&lower);
        let b = stats_key(&upper);
        let allocations = ALLOCATIONS.with(|count| count.replace(None).unwrap());
        assert_eq!(a, Some([0xa1; 32]));
        assert_eq!(a, b);
        assert_eq!(allocations, 0);
        assert_eq!(stats_key("abc"), None);
        assert_eq!(stats_key(&"z".repeat(64)), None);
        assert_eq!(stats_key(&"é".repeat(32)), None);
    }

    #[test]
    fn pending_mutations_do_not_allocate_hash_strings() {
        let hashes: Vec<_> = (0..256).map(|n| format!("{n:064x}")).collect();
        let mut stats = Stats::default();
        stats.claim();
        stats.pending.reserve(hashes.len());
        ALLOCATIONS.with(|count| count.set(Some(0)));
        for hash in &hashes {
            stats.added(hash, 17);
            stats.removed(hash, 17);
            stats.added(hash, 23);
        }
        let allocations = ALLOCATIONS.with(|count| count.replace(None).unwrap());
        assert_eq!(stats.pending.len(), hashes.len());
        assert!(stats.pending.values().all(|size| *size == Some(23)));
        assert_eq!(
            allocations, 0,
            "reserved mutation tracking must not allocate per hash"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("myco-blossom-test-{}-{}", std::process::id(), tag))
    }

    /// `size` answers from metadata, and agrees with what was put.
    #[tokio::test]
    async fn size_matches_what_was_put() {
        let dir = tmp("size");
        let _ = std::fs::remove_dir_all(&dir);
        let store = FsBlobStore::open(&dir).unwrap();

        let bytes = vec![3u8; 12_345];
        let hash = store.put(&bytes).await.unwrap();
        assert_eq!(store.size(&hash).await.unwrap(), Some(12_345));
        assert_eq!(
            store.size(&hash.to_ascii_uppercase()).await.unwrap(),
            Some(12_345)
        );
        assert_eq!(store.size(&"0".repeat(64)).await.unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_name_that_is_not_a_sha256_reaches_nothing() {
        let dir = tmp("escape");
        let _ = std::fs::remove_dir_all(&dir);
        let store = FsBlobStore::open(dir.join("blossom")).unwrap();
        let key = dir.join("user.nsec");
        std::fs::write(&key, b"secret").unwrap();

        for name in ["../user.nsec", key.to_str().unwrap()] {
            assert!(!store.has(name).await);
            assert_eq!(store.get(name).await.unwrap(), None);
            assert_eq!(store.size(name).await.unwrap(), None);
            assert!(!store.remove(name));
        }
        assert!(key.is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn put_get_has_round_trip() {
        let dir = tmp("rt");
        let _ = std::fs::remove_dir_all(&dir);
        let store = FsBlobStore::open(&dir).unwrap();

        let hash = store.put(b"hello blossom").await.unwrap();
        assert_eq!(hash, sha256_hex(b"hello blossom"));
        assert!(store.has(&hash).await);
        assert_eq!(
            store.get(&hash).await.unwrap().as_deref(),
            Some(&b"hello blossom"[..])
        );

        // Idempotent: storing the same bytes returns the same hash, one file.
        store.put(b"hello blossom").await.unwrap();
        assert_eq!(store.count(), 1);

        // Missing blob → None, not an error.
        assert!(!store.has("deadbeef").await);
        assert_eq!(store.get("deadbeef").await.unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persists_across_reopen_and_wipes() {
        let dir = tmp("persist");
        let _ = std::fs::remove_dir_all(&dir);

        let hash = {
            let store = FsBlobStore::open(&dir).unwrap();
            store.put(b"durable").await.unwrap()
        };
        // Re-open: blob survives (it's on disk).
        let store = FsBlobStore::open(&dir).unwrap();
        assert!(store.has(&hash).await);

        store.wipe().await.unwrap();
        assert!(!store.has(&hash).await);
        assert_eq!(store.count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn figures(count: usize, bytes: u64) -> BlobStats {
        BlobStats { count, bytes }
    }

    /// Wait for the background walk `try_stats` started.
    fn settled(store: &FsBlobStore) -> BlobStats {
        for _ in 0..500 {
            if let Some(s) = store.try_stats() {
                return s;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the stats walk never finished");
    }

    /// Once known, the figures follow every mutation without a walk: a new
    /// blob adds, a duplicate does not, a delete subtracts, a wipe zeroes.
    #[tokio::test]
    async fn figures_follow_put_duplicate_remove_and_wipe() {
        let dir = tmp("figures");
        let _ = std::fs::remove_dir_all(&dir);
        let store = FsBlobStore::open(&dir).unwrap();
        assert_eq!(store.stats(), figures(0, 0));

        let a = store.put(&[1u8; 100]).await.unwrap();
        assert_eq!(store.try_stats(), Some(figures(1, 100)));

        // Same bytes again: one file, counted once.
        store.put(&[1u8; 100]).await.unwrap();
        assert_eq!(store.try_stats(), Some(figures(1, 100)));

        store.put(&[2u8; 50]).await.unwrap();
        assert_eq!(store.try_stats(), Some(figures(2, 150)));

        // Delete subtracts; deleting what is gone changes nothing.
        assert!(store.remove(&a.to_ascii_uppercase()));
        assert!(!store.remove(&a));
        assert_eq!(store.try_stats(), Some(figures(1, 50)));

        store.wipe().await.unwrap();
        assert_eq!(store.try_stats(), Some(figures(0, 0)));
        store.put(&[3u8; 7]).await.unwrap();
        assert_eq!(store.try_stats(), Some(figures(1, 7)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `retain_blobs` sets the figures from what it kept.
    #[tokio::test]
    async fn retain_sets_the_figures_from_what_is_kept() {
        let dir = tmp("retain");
        let _ = std::fs::remove_dir_all(&dir);
        let store = FsBlobStore::open(&dir).unwrap();
        let keep = store.put(&[1u8; 30]).await.unwrap();
        store.put(&[2u8; 40]).await.unwrap();

        store.retain_blobs(&[keep].into_iter().collect());
        assert_eq!(store.try_stats(), Some(figures(1, 30)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fresh store asks nothing of the disk on the polling path: the first
    /// `try_stats` is `None` (or, if the walk was quick, the answer), and the
    /// walk lands the true figures for what was already there.
    #[tokio::test]
    async fn first_figures_come_from_a_background_walk() {
        let dir = tmp("walk");
        let _ = std::fs::remove_dir_all(&dir);
        {
            let store = FsBlobStore::open(&dir).unwrap();
            store.put(&[1u8; 10]).await.unwrap();
            store.put(&[2u8; 20]).await.unwrap();
        }
        // A stray temp file is not a blob.
        std::fs::write(dir.join(".tmp-1-x"), b"partial").unwrap();

        let store = FsBlobStore::open(&dir).unwrap();
        // A put before the walk is known must not be counted twice.
        store.put(&[3u8; 5]).await.unwrap();
        assert_eq!(settled(&store), figures(3, 35));
        assert_eq!(store.count(), 3);
        assert_eq!(store.total_bytes(), 35);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Mutations that land while the walk runs are folded in once, whether or
    /// not the walk saw their file.
    #[test]
    fn a_walk_folds_in_what_changed_meanwhile() {
        let dir = tmp("fold");
        let _ = std::fs::remove_dir_all(&dir);
        let store = FsBlobStore::open(&dir).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let gone = rt.block_on(store.put(&[1u8; 10])).unwrap();
        let stays = rt.block_on(store.put(&[2u8; 20])).unwrap();
        // Forget the figures and claim a walk by hand, as `try_stats` would.
        let generation = {
            let mut st = store.stats.state.lock().unwrap();
            st.known = None;
            st.claim()
        };
        // Meanwhile: one removed, one added — both already on disk (or not)
        // by the time the walk reads the directory.
        assert!(store.remove(&gone));
        let fresh = rt.block_on(store.put(&[3u8; 30])).unwrap();
        store.stats.walk(&store.root, generation);
        assert_eq!(store.try_stats(), Some(figures(2, 50)));
        assert!(store.remove(&fresh));
        assert!(store.remove(&stays));
        assert_eq!(store.try_stats(), Some(figures(0, 0)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
