//! Bounded-memory replacement of the expiry log. The caller holds the set lock.
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

pub(super) fn rewrite(path: &Path, expiring: &BTreeSet<(u64, [u8; 32])>) -> io::Result<()> {
    let tmp = path.with_extension("log.tmp");
    let mut writer = BufWriter::new(File::create(&tmp)?);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (exp, id) in expiring {
        let mut hex = [0u8; 64];
        for (byte, pair) in id.iter().zip(hex.as_chunks_mut::<2>().0) {
            pair[0] = HEX[(byte >> 4) as usize];
            pair[1] = HEX[(byte & 15) as usize];
        }
        write!(writer, "{exp} ")?;
        writer.write_all(&hex)?;
        writer.write_all(b"\n")?;
    }
    // Drop ignores flush errors: do not replace the old log until this succeeds.
    writer.flush()?;
    std::fs::rename(&tmp, path)
}
