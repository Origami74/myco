//! Exercise the actual control client without requiring a running FIPS node.
// Including the module also lets a lightweight standalone harness run these tests.
#[path = "../src/control_client.rs"]
// Most commands are unused by this integration target, but used by the app.
#[allow(dead_code)]
mod control_client;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use control_client::ControlClient;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct CountingAllocator;

thread_local! {
    // Only the current-thread runtime is counted; parallel tests cannot interfere.
    static WATCH: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

fn record(size: usize) {
    let _ = WATCH.try_with(|watch| {
        if let Some((watched_size, count)) = watch.get() {
            if size == watched_size {
                watch.set(Some((watched_size, count + 1)));
            }
        }
    });
}

// SAFETY: every allocation/deallocation is forwarded unchanged to System.
// The counter uses allocation-free thread-local Cells, never allocator recursion.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

struct Watch;

impl Watch {
    fn start(size: usize) -> Self {
        WATCH.with(|watch| {
            assert!(watch.get().is_none());
            watch.set(Some((size, 0)));
        });
        Self
    }

    fn count(&self) -> usize {
        WATCH.with(|watch| watch.get().unwrap().1)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        WATCH.with(|watch| watch.set(None));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn peer_poll_allocates_large_diagnostic_strings_only_during_json_parse() {
    // Non-power-of-two size distinguishes these owned JSON strings from the
    // socket/read buffer growth. Unknown diagnostic fields must still be parsed,
    // but show_peers never consumes or needs a second copy of them.
    const DIAGNOSTIC_BYTES: usize = 16_381;
    let mut results = Vec::new();
    for peer_count in [1, 16] {
        let rows: Vec<_> = (0..peer_count)
            .map(|i| {
                json!({
                    "npub": format!("npub1peer{i}"),
                    "node_addr": format!("addr{i}"),
                    "connectivity": "stale",
                    "transport_type": "udp",
                    "mmp": { "srtt_ms": 42.5, "diagnostic": "x".repeat(DIAGNOSTIC_BYTES) },
                    "paths": [{ "transport_type": "udp", "transport": "aware2",
                        "state": "live", "active": true, "role": "normal" }]
                })
            })
            .collect();
        let response = format!("{}\n", json!({ "status": "ok", "data": { "peers": rows } }));

        // Calibrate against parsing this exact wire payload, not a brittle total
        // allocation budget dependent on Tokio internals or JSON map layout.
        let watch = Watch::start(DIAGNOSTIC_BYTES);
        let parsed: Value = serde_json::from_str(&response).unwrap();
        let parse_allocations = watch.count();
        drop(watch);
        assert_eq!(parse_allocations, peer_count);
        drop(parsed);

        let dir = std::env::temp_dir().join(format!(
            "myco-ctl-alloc-{}-{peer_count}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("control.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let client = ControlClient::new(path.to_str().unwrap());
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut request = String::new();
            BufReader::new(reader)
                .read_line(&mut request)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&request).unwrap(),
                json!({"command": "show_peers"})
            );
            writer.write_all(response.as_bytes()).await.unwrap();
        };
        let watch = Watch::start(DIAGNOSTIC_BYTES);
        let ((), peers) = tokio::join!(server, client.show_peers());
        let poll_allocations = watch.count();
        drop(watch);
        let peers = peers.unwrap();
        assert_eq!(peers.len(), peer_count);
        for (i, peer) in peers.iter().enumerate() {
            assert_eq!(peer.npub, format!("npub1peer{i}"));
            assert!(peer.connected);
            assert_eq!(peer.srtt_ms, Some(42.5));
            assert_eq!(peer.paths[0].lane, "aware");
            assert!(peer.paths[0].active);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        eprintln!("peers={peer_count}: parse={parse_allocations}, poll={poll_allocations} diagnostic allocations ({DIAGNOSTIC_BYTES} bytes each)");
        results.push((peer_count, poll_allocations, parse_allocations));
    }
    for (peer_count, poll, parse) in results {
        assert_eq!(
            poll, parse,
            "{peer_count}-peer poll must not clone diagnostic strings after parsing"
        );
    }
}
