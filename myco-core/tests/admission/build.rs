use std::{env, fs, path::PathBuf};

// Copy complete method bodies verbatim, never a handwritten model of admission.
fn item(source: &str, start: &str) -> String {
    let begin = source.find(start).expect("source item start");
    let open = begin + source[begin..].find('{').expect("source item body");
    let mut depth = 0;
    for (offset, byte) in source.as_bytes()[open..].iter().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return source[begin..=open + offset].to_owned();
                }
            }
            _ => {}
        }
    }
    panic!("unclosed source item");
}

fn main() {
    println!("cargo:rerun-if-changed=../../src/content.rs");
    println!("cargo:rerun-if-changed=../../src/tiered.rs");
    let source = fs::read_to_string("../../src/content.rs").unwrap();
    let mut generated = String::from("use nostr::Event; use std::sync::Arc;\n");
    for name in ["REMEMBER_PER_BATCH", "REMEMBER_IN_FLIGHT"] {
        let line = source
            .lines()
            .find(|line| line.starts_with(&format!("const {name}:")))
            .unwrap();
        generated.push_str(line);
        generated.push('\n');
    }
    // Only fields these methods use: no fake cache, relay, semaphore or event.
    generated.push_str("pub struct Content {\n");
    for name in ["event_cache", "keep_seen", "remembering"] {
        let fields = item(&source, "pub struct Content {");
        let line = fields
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("{name}:")))
            .unwrap();
        generated.push_str(line);
        generated.push('\n');
    }
    generated.push_str("}\nimpl Content {\n");
    generated.push_str(&item(&source, "    pub fn keep_seen<'a>("));
    generated.push_str(&item(&source, "    pub fn remember<'a>("));
    generated.push_str("}\n");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("content.rs"), generated).unwrap();
    let tiered = fs::read_to_string("../../src/tiered.rs").unwrap();
    fs::write(
        out.join("private.rs"),
        item(&tiered, "pub(crate) fn is_private("),
    )
    .unwrap();
}
