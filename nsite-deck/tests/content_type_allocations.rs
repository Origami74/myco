use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

struct CountingAllocator;
thread_local! {
    static COUNT: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNT.with(|count| {
            if let Some((calls, bytes)) = count.get() {
                count.set(Some((calls + 1, bytes + layout.size())));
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
fn mime_inference_preserves_case_and_path_semantics_without_allocating() {
    let cases = [
        ("html", "text/html; charset=utf-8"),
        ("htm", "text/html; charset=utf-8"),
        ("css", "text/css; charset=utf-8"),
        ("js", "text/javascript; charset=utf-8"),
        ("mjs", "text/javascript; charset=utf-8"),
        ("json", "application/json; charset=utf-8"),
        ("xml", "application/xml; charset=utf-8"),
        ("txt", "text/plain; charset=utf-8"),
        ("md", "text/plain; charset=utf-8"),
        ("svg", "image/svg+xml"),
        ("png", "image/png"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("gif", "image/gif"),
        ("webp", "image/webp"),
        ("avif", "image/avif"),
        ("bmp", "image/bmp"),
        ("ico", "image/x-icon"),
        ("wasm", "application/wasm"),
        ("woff", "font/woff"),
        ("woff2", "font/woff2"),
        ("ttf", "font/ttf"),
        ("otf", "font/otf"),
        ("mp4", "video/mp4"),
        ("webm", "video/webm"),
        ("mp3", "audio/mpeg"),
        ("ogg", "audio/ogg"),
        ("wav", "audio/wav"),
        ("pdf", "application/pdf"),
    ];
    let mut fixtures = Vec::new();
    for (ext, mime) in cases {
        // Exhaust every ASCII case permutation, not just all-uppercase.
        for mask in 0..(1 << ext.len()) {
            let varied: String = ext
                .chars()
                .enumerate()
                .map(|(i, c)| {
                    if mask & (1 << i) != 0 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect();
            fixtures.push((format!("/directory.with.dot/file.{varied}"), mime));
        }
    }
    let fallback = "application/octet-stream";
    for path in [
        "",
        "/",
        "/noext",
        "/dir.html/noext",
        "/file.",
        "/file.wasm.gz",
        "/file.unknown",
        "/file.é",
        "/file.İ",
        "/file.ＪＳ",
        "/file.js?query",
        "/file.html/",
        "/file.verylongextension",
    ] {
        fixtures.push((path.into(), fallback));
    }
    fixtures.push(("/.HTML".into(), "text/html; charset=utf-8"));
    let mut calls = 0;
    let mut bytes = 0;
    for (path, expected) in &fixtures {
        COUNT.with(|count| count.set(Some((0, 0))));
        let actual = black_box(nsite_deck::content_type::from_path(black_box(path)));
        let measured = COUNT.with(|count| count.replace(None).unwrap());
        assert_eq!(actual, *expected, "{path}");
        calls += measured.0;
        bytes += measured.1;
    }
    eprintln!(
        "{} lookups: {calls} allocation requests, {bytes} requested bytes",
        fixtures.len()
    );
    assert_eq!((calls, bytes), (0, 0), "MIME inference must not allocate");
}
