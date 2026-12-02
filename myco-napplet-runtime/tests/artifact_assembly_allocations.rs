//! Standalone: rustc --edition=2021 --test tests/artifact_assembly_allocations.rs.
//! Only assembly is measured; fixtures, policy construction and assertions are not.
#[path = "../src/artifact.rs"]
mod artifact;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use artifact::{assemble, CspPolicy, Injection, SrcdocArtifact};

struct CountingAllocator;

#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    allocations: usize,
    reallocations: usize,
    requested_bytes: usize,
}

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static COUNTS: Cell<Counts> = const { Cell::new(Counts {
        allocations: 0, reallocations: 0, requested_bytes: 0,
    }) };
}

fn record(bytes: usize, reallocation: bool) {
    let _ = ENABLED.try_with(|enabled| {
        if enabled.get() {
            COUNTS.with(|counts| {
                let mut current = counts.get();
                if reallocation {
                    current.reallocations += 1;
                } else {
                    current.allocations += 1;
                }
                current.requested_bytes += bytes;
                counts.set(current);
            });
        }
    });
}

// SAFETY: Every operation delegates unchanged to System with the same contract.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size(), false);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size(), false);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size, true);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn measured_assembly(html: &str, injection: &Injection<'_>) -> (SrcdocArtifact, Counts) {
    struct DisableOnDrop;
    impl Drop for DisableOnDrop {
        fn drop(&mut self) {
            ENABLED.with(|enabled| enabled.set(false));
        }
    }

    COUNTS.with(|counts| counts.set(Counts::default()));
    ENABLED.with(|enabled| assert!(!enabled.replace(true)));
    let guard = DisableOnDrop;
    let out = assemble(html, injection);
    drop(guard);
    (out, COUNTS.with(Cell::get))
}

fn assert_single_buffer(html: &str, injection: &Injection<'_>, expected: &str) {
    let (out, counts) = measured_assembly(html, injection);
    assert_eq!(
        out.as_str(),
        expected,
        "assembly must remain byte-for-byte identical"
    );
    eprintln!("output_bytes={}, {counts:?}", out.as_str().len());
    assert_eq!(
        counts.allocations + counts.reallocations,
        1,
        "final assembly must use one allocation, including CSP escaping: {counts:?}"
    );
    assert_eq!(counts.reallocations, 0);
    assert_eq!(
        counts.requested_bytes,
        expected.len(),
        "reserve the exact final byte length"
    );
}

#[test]
fn absent_and_empty_preludes_preserve_their_distinct_wrappers() {
    for (prelude_js, script) in [(None, ""), (Some(""), "<script></script>\n")] {
        let injection = Injection {
            csp: CspPolicy::custom(""),
            prelude_js,
        };
        let expected = format!(
            "<!doctype html>\n<meta http-equiv=\"Content-Security-Policy\" content=\"\">\n{script}<p>🌱</p>"
        );
        assert_single_buffer("\u{2003}<p>🌱</p>", &injection, &expected);
    }
}

#[test]
fn unicode_and_dense_script_endings_keep_case_sensitive_replacement() {
    let prelude = "🌱</script</script></SCRIPT></Script></scrip</scripture>終".repeat(4096);
    let injection = Injection {
        csp: CspPolicy::custom("🌱&amp;\"<終>'&<>\""),
        prelude_js: Some(&prelude),
    };
    let escaped = "🌱<\\/script<\\/script></SCRIPT></Script></scrip<\\/scripture>終".repeat(4096);
    let expected = format!(
        "<!doctype html>\n<meta http-equiv=\"Content-Security-Policy\" content=\"🌱&amp;amp;&quot;&lt;終&gt;'&amp;&lt;&gt;&quot;\">\n<script>{escaped}</script>\n<!-- <head> --><p>&body unchanged</p>"
    );
    assert_single_buffer(
        " \n<!DoCtYpE html>\u{2003}<!-- <head> --><p>&body unchanged</p>",
        &injection,
        &expected,
    );
}

#[test]
fn doctype_edge_cases_and_default_policy_use_one_exact_buffer() {
    let injection = Injection::default();
    for (html, body) in [
        ("", ""),
        (" \n\u{2003}", ""),
        ("<!DOCTYPE unfinished", ""),
        ("<!doctype>", ""),
        ("<!doctyp", "<!doctyp"),
        (" 🌱<!doctype html>", "🌱<!doctype html>"),
        (
            " <!-- <!doctype html> --><p>x</p>",
            "<!-- <!doctype html> --><p>x</p>",
        ),
    ] {
        let expected = format!(
            "<!doctype html>\n<meta http-equiv=\"Content-Security-Policy\" content=\"{}\">\n{body}",
            injection.csp.as_str(),
        );
        assert_single_buffer(html, &injection, &expected);
    }
}

#[test]
fn large_shipped_prelude_and_custom_csp_use_one_exact_buffer() {
    let prelude = concat!(
        include_str!("../assets/vendor/napplet-shim-prelude.global.js"),
        "\n",
        include_str!("../assets/myco-prelude.js"),
    );
    let injection = Injection {
        csp: CspPolicy::custom(
            "default-src 'none'; report-uri \"<&endpoint>\"; script-src 'unsafe-inline'",
        ),
        prelude_js: Some(prelude),
    };
    let expected = format!(
        "<!doctype html>\n<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; report-uri &quot;&lt;&amp;endpoint&gt;&quot;; script-src 'unsafe-inline'\">\n<script>{}</script>\n<html><body><p>napplet 🌱</p></body></html>",
        prelude.replace("</script", "<\\/script"),
    );
    assert_single_buffer(
        " \n<!DOCTYPE html>\n<html><body><p>napplet 🌱</p></body></html>",
        &injection,
        &expected,
    );
}
