use std::{env, fs, path::PathBuf};

fn between<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    let from = source.find(start).expect(start);
    let to = from + source[from..].find(end).expect(end);
    &source[from..to]
}

fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../..");
    let core = root.join("myco-core/src/resource_https.rs");
    let seam = root.join("myco-napplet-runtime/src/seams.rs");
    let testing = root.join("myco-napplet-runtime/src/testing.rs");
    println!("cargo:rerun-if-changed={}", core.display());
    println!("cargo:rerun-if-changed={}", seam.display());
    println!("cargo:rerun-if-changed={}", testing.display());
    let core = fs::read_to_string(core).unwrap();
    let seam = fs::read_to_string(seam).unwrap();
    let testing = fs::read_to_string(testing).unwrap();
    let account = root.join("myco-core/src/account.rs");
    println!("cargo:rerun-if-changed={}", account.display());
    let account = fs::read_to_string(account).unwrap();
    let picture = between(
        &account,
        "    async fn load_picture(&self, url: &str) -> Option<Vec<u8>> {",
        "    // --- helpers",
    );
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("account_picture.rs"),
        format!("impl Account {{\n{picture}\n}}\n"),
    )
    .unwrap();
    // Extract whole items verbatim, not an imitation of the production algorithm.
    let source = [
        between(&core, "type Gate =", "struct Inner {"),
        between(
            &core,
            "#[async_trait::async_trait]\nimpl HttpsFetcher",
            "impl Inner {",
        ),
        between(
            &seam,
            "#[async_trait]\npub trait HttpsFetcher",
            "/// Puts a napplet's bytes",
        ),
        between(
            &testing,
            "#[derive(Default)]\npub struct MemHttps",
            "/// A picked file held in memory",
        ),
    ]
    .join("\n");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("production.rs"),
        source,
    )
    .unwrap();
}
