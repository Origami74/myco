//! Exact-source helper, inherent method and export caller; only unrelated
//! Content/store plumbing is substituted to avoid the workspace FIPS build.
#![allow(dead_code)]
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct FsBlobStore {
    root: PathBuf,
}
impl FsBlobStore {
    fn blob_path(&self, hash: &str) -> PathBuf {
        self.root.join(hash)
    }
}
pub struct Content {
    store: Arc<FsBlobStore>,
}
impl Content {
    fn blobs_local(&self) -> Option<Arc<FsBlobStore>> {
        Some(self.store.clone())
    }
}
fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn is_sha256_hex(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}
// The original export calls this seam. Its real implementation also reads a
// whole file into a Vec; keep it only to run the same test against the baseline.
mod nsite_deck {
    pub mod seams {
        pub trait BlobStore {
            async fn get(&self, hash: &str) -> anyhow::Result<Option<Vec<u8>>>;
        }
    }
}
impl nsite_deck::seams::BlobStore for FsBlobStore {
    async fn get(&self, hash: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match std::fs::read(self.blob_path(hash)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}
extern crate self as myco_blossom;
pub use verified_copy::VerifiedCopy;
include!(concat!(env!("OUT_DIR"), "/export.rs"));

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        io::Write,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    struct Allocator;
    static TRACK: AtomicBool = AtomicBool::new(false);
    static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
    static LARGEST: AtomicUsize = AtomicUsize::new(0);
    unsafe impl GlobalAlloc for Allocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if TRACK.load(Ordering::Relaxed) {
                ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed);
                LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
            }
            System.alloc(layout)
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            System.dealloc(ptr, layout)
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            if TRACK.load(Ordering::Relaxed) {
                ALLOCATED.fetch_add(size, Ordering::Relaxed);
                LARGEST.fetch_max(size, Ordering::Relaxed);
            }
            System.realloc(ptr, layout, size)
        }
    }
    #[global_allocator]
    static ALLOCATOR: Allocator = Allocator;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Fixture {
        dir: PathBuf,
        content: Content,
        hash: String,
    }
    impl Fixture {
        fn new(chunks: usize) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "myco-verified-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&dir).unwrap();
            let root = dir.join("blobs");
            std::fs::create_dir(&root).unwrap();
            let mut file = std::fs::File::create(root.join("fixture")).unwrap();
            let mut hasher = Sha256::new();
            let block = [0x5a; 16384];
            for _ in 0..chunks {
                file.write_all(&block).unwrap();
                hasher.update(block);
            }
            drop(file);
            let hash = hex::encode(hasher.finalize());
            std::fs::rename(root.join("fixture"), root.join(&hash)).unwrap();
            Self {
                dir,
                content: Content {
                    store: Arc::new(FsBlobStore { root }),
                },
                hash,
            }
        }
        fn dest(&self) -> PathBuf {
            self.dir.join("out/update.apk")
        }
        fn run(&self) -> anyhow::Result<()> {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(export(&self.content, &self.hash, &self.dest()))
        }
        fn output_names(&self) -> Vec<String> {
            std::fs::read_dir(self.dest().parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn missing_blob_keeps_destination_and_existing_message() {
        let f = Fixture::new(1);
        std::fs::create_dir_all(f.dest().parent().unwrap()).unwrap();
        std::fs::write(f.dest(), b"previous").unwrap();
        std::fs::remove_file(f.content.store.blob_path(&f.hash)).unwrap();
        assert_eq!(
            f.run().unwrap_err().to_string(),
            "The update isn't on this phone"
        );
        assert_eq!(std::fs::read(f.dest()).unwrap(), b"previous");
        assert_eq!(f.output_names(), ["update.apk"]);
    }

    #[test]
    fn empty_blob_and_uppercase_hash_export_successfully() {
        let mut f = Fixture::new(0);
        f.hash.make_ascii_uppercase();
        f.run().unwrap();
        assert_eq!(std::fs::metadata(f.dest()).unwrap().len(), 0);
        assert_eq!(f.output_names(), ["update.apk"]);
    }

    #[test]
    fn rename_failure_preserves_destination_directory_and_cleans_temporary() {
        let f = Fixture::new(5);
        std::fs::create_dir_all(f.dest()).unwrap();
        std::fs::write(f.dest().join("keep"), b"untouched").unwrap();
        assert!(f.run().is_err());
        assert_eq!(std::fs::read(f.dest().join("keep")).unwrap(), b"untouched");
        assert_eq!(f.output_names(), ["update.apk"]);
    }

    #[test]
    fn non_directory_parent_fails_without_changing_existing_file() {
        let f = Fixture::new(5);
        std::fs::write(f.dest().parent().unwrap(), b"not a directory").unwrap();
        assert!(f.run().is_err());
        assert_eq!(
            std::fs::read(f.dest().parent().unwrap()).unwrap(),
            b"not a directory"
        );
    }

    #[test]
    fn source_read_failure_removes_temporary() {
        let f = Fixture::new(5);
        let source = f.content.store.blob_path(&f.hash);
        std::fs::remove_file(&source).unwrap();
        std::fs::create_dir(&source).unwrap();
        assert!(f.run().is_err());
        assert!(f.output_names().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_collisions_are_not_followed_and_output_is_private() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let f = Fixture::new(5);
        let parent = f.dest().parent().unwrap().to_owned();
        std::fs::create_dir_all(&parent).unwrap();
        let victim = f.dir.join("victim");
        std::fs::write(&victim, b"do not overwrite").unwrap();
        // Also ensure rename replaces a destination symlink, not its target.
        symlink(&victim, f.dest()).unwrap();
        for i in 0..128 {
            symlink(
                &victim,
                parent.join(format!(".myco-export-{}-{i}.part", std::process::id())),
            )
            .unwrap();
        }
        f.run().unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"do not overwrite");
        assert!(!std::fs::symlink_metadata(f.dest())
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::metadata(f.dest()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(f.output_names().len(), 129);
    }

    #[test]
    fn concurrent_exports_use_distinct_temporaries() {
        let f = Fixture::new(128);
        let other = Fixture::new(1);
        let barrier = Arc::new(std::sync::Barrier::new(8));
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for i in 0..8 {
                let barrier = barrier.clone();
                let store = f.content.store.clone();
                let other_store = other.content.store.clone();
                let hash = if i % 2 == 0 {
                    f.hash.clone()
                } else {
                    other.hash.clone()
                };
                let dest = f.dest();
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    let store = if i % 2 == 0 { store } else { other_store };
                    assert_eq!(
                        store.copy_verified_to(&hash, &dest).unwrap(),
                        VerifiedCopy::Copied
                    );
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }
        });
        let actual = sha256_hex(&std::fs::read(f.dest()).unwrap());
        assert!(actual == f.hash || actual == other.hash);
        assert_eq!(f.output_names(), ["update.apk"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_failure_preserves_destination_and_cleans_temporary() {
        let f = Fixture::new(128);
        std::fs::create_dir_all(f.dest().parent().unwrap()).unwrap();
        std::fs::write(f.dest(), b"previous").unwrap();
        // Impose a per-file write limit in a subprocess, ignoring SIGXFSZ so
        // write_all returns EFBIG. Works even when tests run as root.
        let output = std::process::Command::new("sh")
            .args(["-c", "ulimit -f 1; trap '' XFSZ; exec \"$1\" --exact tests::write_failure_child --nocapture", "sh"])
            .arg(std::env::current_exe().unwrap())
            .env("MYCO_WRITE_FAILURE_ROOT", &f.dir)
            .env("MYCO_WRITE_FAILURE_HASH", &f.hash)
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read(f.dest()).unwrap(), b"previous");
        assert_eq!(f.output_names(), ["update.apk"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn write_failure_child() {
        let Some(root) = std::env::var_os("MYCO_WRITE_FAILURE_ROOT") else {
            return;
        };
        let dir = PathBuf::from(root);
        let store = FsBlobStore {
            root: dir.join("blobs"),
        };
        let hash = std::env::var("MYCO_WRITE_FAILURE_HASH").unwrap();
        let err = store
            .copy_verified_to(&hash, &dir.join("out/update.apk"))
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(),
            Some(27)
        ); // EFBIG
    }

    #[test]
    fn malformed_hash_is_rejected_by_store_before_filesystem_access() {
        let f = Fixture::new(1);
        for hash in [
            "",
            "../outside",
            &"g".repeat(64),
            &"a".repeat(63),
            &"a".repeat(65),
        ] {
            let err = f
                .content
                .store
                .copy_verified_to(hash, &f.dest())
                .unwrap_err();
            assert!(err.to_string().starts_with("not a sha256:"), "{err}");
        }
        assert!(!f.dest().parent().unwrap().exists());
    }

    #[test]
    fn corrupt_blob_never_creates_a_destination() {
        let f = Fixture::new(5);
        std::fs::write(f.content.store.blob_path(&f.hash), b"damaged").unwrap();
        assert_eq!(
            f.run().unwrap_err().to_string(),
            "The kept update is damaged"
        );
        assert!(!f.dest().exists());
        assert!(f.output_names().is_empty());
    }

    #[test]
    fn malformed_hash_is_rejected_by_export_caller() {
        let mut f = Fixture::new(1);
        f.hash = "../outside".to_owned();
        assert!(f
            .run()
            .unwrap_err()
            .to_string()
            .starts_with("not a sha256:"));
        assert!(!f.dest().parent().unwrap().exists());
    }

    #[test]
    fn corruption_preserves_destination_and_removes_temporary() {
        let f = Fixture::new(5);
        std::fs::create_dir_all(f.dest().parent().unwrap()).unwrap();
        std::fs::write(f.dest(), b"previous installer").unwrap();
        std::fs::write(f.content.store.blob_path(&f.hash), b"damaged").unwrap();
        assert_eq!(
            f.run().unwrap_err().to_string(),
            "The kept update is damaged"
        );
        assert_eq!(std::fs::read(f.dest()).unwrap(), b"previous installer");
        assert_eq!(f.output_names(), ["update.apk"]);
    }

    #[test]
    fn export_large_blob_with_bounded_heap_allocation() {
        let f = Fixture::new(128); // 2 MiB, much larger than the copy buffer.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async { tokio::task::spawn_blocking(|| {}).await.unwrap() });
        ALLOCATED.store(0, Ordering::Relaxed);
        LARGEST.store(0, Ordering::Relaxed);
        TRACK.store(true, Ordering::SeqCst);
        let result = rt.block_on(export(&f.content, &f.hash, &f.dest()));
        TRACK.store(false, Ordering::SeqCst);
        result.unwrap();
        let total = ALLOCATED.load(Ordering::Relaxed);
        let largest = LARGEST.load(Ordering::Relaxed);
        eprintln!("export allocated {total} cumulative heap bytes; largest allocation {largest}");
        assert!(
            total < 256 * 1024,
            "export allocation must not scale with APK size: {total} bytes, largest {largest}"
        );
        assert_eq!(
            std::fs::read(f.dest()).unwrap(),
            std::fs::read(f.content.store.blob_path(&f.hash)).unwrap()
        );
        assert_eq!(f.output_names(), ["update.apk"]);
    }
}
