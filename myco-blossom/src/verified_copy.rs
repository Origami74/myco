//! Blocking, bounded-memory export of a content-addressed file.
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The outcome of a verified export. Neither failure outcome replaces the destination.
#[derive(Debug, PartialEq, Eq)]
pub enum VerifiedCopy {
    Copied,
    Missing,
    HashMismatch,
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) fn copy(source: &Path, hash: &str, dest: &Path) -> anyhow::Result<VerifiedCopy> {
    let mut source = match File::open(source) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(VerifiedCopy::Missing),
        Err(e) => return Err(e.into()),
    };
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let (tmp, mut out) = loop {
        let tmp = parent.join(format!(
            ".myco-export-{}-{}.part",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&tmp) {
            Ok(file) => break (Temporary(tmp), file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 32 * 1024];
    loop {
        let n = match source.read(&mut buffer) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        out.write_all(&buffer[..n])?;
    }
    if hex::encode(hasher.finalize()) != hash {
        return Ok(VerifiedCopy::HashMismatch);
    }
    drop(out);
    std::fs::rename(&tmp.0, dest)?;
    Ok(VerifiedCopy::Copied)
}
