use std::{env, fs, path::PathBuf};

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    // Compile the exact production store/server, adding only a child test module.
    let server = root.join("../../src/server.rs");
    let lib = root.join("../../src/lib.rs");
    let seams = root.join("../../../nsite-deck/src/seams.rs");
    let tests = root.join("route_tests.rs");
    for path in [&server, &lib, &seams, &tests] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let source = fs::read_to_string(seams).unwrap();
    // Only the exact BlobStore seam is needed, not nsite-deck's FIPS graph.
    let start = source.find("#[async_trait]\npub trait BlobStore").unwrap();
    let end = source[start..].find("\n}\n").unwrap() + start + 3;
    fs::write(
        out.join("seam.rs"),
        format!("use async_trait::async_trait;\n{}", &source[start..end]),
    )
    .unwrap();
    fs::write(
        out.join("server.rs"),
        format!(
            "{}\n#[cfg(test)]\n#[path = {:?}]\nmod early_gate_tests;\n",
            fs::read_to_string(server).unwrap(),
            tests
        ),
    )
    .unwrap();
    let source = fs::read_to_string(lib).unwrap().replace(
        "pub mod server;",
        &format!("#[path = {:?}] pub mod server;", out.join("server.rs")),
    );
    fs::write(out.join("store.rs"), source).unwrap();
    fs::write(
        out.join("root.rs"),
        format!(
            "#[path = {:?}] mod store; pub use store::*;",
            out.join("store.rs")
        ),
    )
    .unwrap();
}
