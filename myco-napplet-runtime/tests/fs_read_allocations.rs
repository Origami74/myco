//! Payload ownership regression through the real picker/read handler.
#![cfg(unix)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Write;
use std::sync::Arc;

use base64::Engine as _;
use myco_napplet_runtime::dispatch::Outcome;
use myco_napplet_runtime::nap::fs::{self, MAX_READ_BYTES};
use myco_napplet_runtime::seams::PickedFile;
use myco_napplet_runtime::session::{NappletIdentity, Session};
use myco_napplet_runtime::Envelope;
use serde_json::json;

thread_local! {
    // (minimum allocation size, matching allocation requests), current thread only.
    static PAYLOAD_ALLOCS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

fn record(size: usize) {
    let _ = PAYLOAD_ALLOCS.try_with(|counter| {
        if let Some((minimum, count)) = counter.get() {
            counter.set(Some((minimum, count + usize::from(size >= minimum))));
        }
    });
}

struct CountingAllocator;
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

struct Measurement;
impl Drop for Measurement {
    fn drop(&mut self) {
        PAYLOAD_ALLOCS.with(|counter| counter.set(None));
    }
}

#[test]
fn fs_read_allocates_the_encoded_payload_only_once() {
    let raw: Vec<u8> = (0..MAX_READ_BYTES as usize).map(|i| i as u8).collect();
    // Real positional file I/O, unlinked immediately so a panic leaves no fixture.
    let path = std::env::temp_dir().join(format!("myco-fs-read-{}.bin", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    file.write_all(&raw).unwrap();
    let file = Arc::new(file);
    let mut session = Session::new(NappletIdentity::new("files", "aggregate"), ["fs"]);
    session.on_ready();
    let Outcome::FsPick(pick) = fs::handle(&session, &Envelope::new("fs.pickFile").with_id("pick"))
    else {
        panic!("expected file picker");
    };
    let picked = pick.answer(
        &session,
        vec![PickedFile {
            name: "bytes.bin".into(),
            mime: None,
            readable: true,
            writable: false,
            bytes: file.clone(),
        }],
    );
    let virtual_path = picked.field("result").unwrap()["entries"][0]["path"]
        .as_str()
        .unwrap();

    // Maximum read, non-aligned range, truncated tail, exact/past EOF,
    // zero-length read before EOF, and an actually empty file.
    for (offset, length) in [
        (0, MAX_READ_BYTES),
        (7, 65_537),
        (MAX_READ_BYTES - 4097, 8192),
        (MAX_READ_BYTES, 4096),
        (MAX_READ_BYTES + 1, 4096),
        (0, 0),
    ] {
        let start = (offset as usize).min(raw.len());
        let end = start.saturating_add(length as usize).min(raw.len());
        let expected = &raw[start..end];
        let encoded = base64::engine::general_purpose::STANDARD.encode(expected);
        let request = Envelope::new("fs.read")
            .with_id("read")
            .with_field("path", virtual_path)
            .with_field("options", json!({"offset": offset, "length": length}));
        // For nonempty cases encoded bytes exceed the raw read buffer and
        // metadata sizes. No response serialization or fixture allocation here.
        PAYLOAD_ALLOCS.with(|counter| counter.set(Some((encoded.len().max(4096), 0))));
        let measurement = Measurement;
        let response = fs::handle(&session, &request);
        let allocations = PAYLOAD_ALLOCS.with(|counter| counter.get().unwrap().1);
        drop(measurement);
        let Outcome::Reply(replies) = response else {
            panic!("expected read reply");
        };
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].msg_type, "fs.read.result");
        assert_eq!(
            replies[0].field("result").unwrap(),
            &json!({
                "data": encoded,
                "offset": offset,
                "bytesRead": expected.len(),
                "eof": offset + expected.len() as u64 >= raw.len() as u64,
                "size": raw.len(),
            })
        );
        println!("offset={offset} length={length}: {allocations} encoded-payload-sized allocation requests");
        assert_eq!(
            allocations,
            usize::from(!expected.is_empty()),
            "fs.read must move its encoded String into the result, not copy it"
        );
    }

    // The same real picked file can become empty between reads.
    file.set_len(0).unwrap();
    let Outcome::Reply(replies) = fs::handle(
        &session,
        &Envelope::new("fs.read")
            .with_id("empty")
            .with_field("path", virtual_path),
    ) else {
        panic!("expected read reply");
    };
    assert_eq!(
        replies[0].field("result").unwrap(),
        &json!({"data": "", "offset": 0, "bytesRead": 0, "eof": true, "size": 0})
    );
}
