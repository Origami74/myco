use std::{env, fs, path::PathBuf};

fn main() {
    let source =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../src/relay_pool.rs");
    println!("cargo:rerun-if-changed={}", source.display());
    let text = fs::read_to_string(source).unwrap();
    let start = text.find("fn event_out(").unwrap();
    let end = start + text[start..].find("\n}").unwrap() + 2;
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("event_out.rs");
    fs::write(out, &text[start..end]).unwrap();
}
