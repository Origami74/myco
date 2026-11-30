use std::{env, fs, path::PathBuf};

// Deliberately fail on ambiguous or changed boundaries rather than silently
// exercising a stale copy. Every extracted item is written verbatim.
fn between<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
    assert_eq!(source.matches(start).count(), 1, "start shape: {start}");
    let at = source.find(start).unwrap();
    let rest = &source[at..];
    let stop = rest.find(end).expect("end shape changed");
    &rest[..stop]
}
fn read(path: PathBuf) -> String {
    println!("cargo:rerun-if-changed={}", path.display());
    fs::read_to_string(path).unwrap()
}
fn constants(source: &str) -> String {
    ["KIND_ROOT", "KIND_NAMED"]
        .map(|name| {
            let marker = format!("pub const {name}:");
            let lines: Vec<_> = source.lines().filter(|l| l.starts_with(&marker)).collect();
            assert_eq!(lines.len(), 1);
            lines[0].to_owned() + "\n"
        })
        .concat()
}
fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest.join("../../..").canonicalize().unwrap();
    let neighbor = root.join("myco-core/src/neighbor");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let tests = manifest.join("regression.rs");
    println!("cargo:rerun-if-changed={}", tests.display());
    let mut link = read(neighbor.join("link.rs"));
    link.push_str(&format!(
        "\n#[cfg(test)] #[path = {tests:?}] pub(crate) mod selection_regression;\n"
    ));
    fs::write(out.join("link.rs"), link).unwrap();
    let nearby = read(neighbor.join("nearby.rs"));
    let reach = between(
        &nearby,
        "#[derive(Debug, Clone, Copy, PartialEq, Eq)]\npub enum Reach {",
        "\n}\n",
    )
    .to_owned()
        + "\n}";
    let model = read(root.join("myco-napplet-runtime/src/nap/neighbor/model.rs"));
    let offer = between(&model, "#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]\n#[serde(rename_all = \"camelCase\")]\npub struct Offer {", "\n}\n").to_owned() + "\n}";
    let runtime_constants = constants(&read(root.join("myco-napplet-runtime/src/manifest/mod.rs")));
    let nsite_constants = constants(&read(root.join("nsite-deck/src/model.rs")));
    let mut store = read(neighbor.join("store.rs"));
    let imports = store.find("\nuse ").expect("store imports changed");
    store.insert_str(imports, "\nuse crate::runtime as myco_napplet_runtime;");
    fs::write(out.join("store.rs"), store).unwrap();
    let data = read(neighbor.join("data.rs"));
    let provenance = between(
        &data,
        "#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]\npub struct Provenance {",
        "/// Whether [`Scoped::add`] kept an event.",
    );
    let visibility = between(
        &data,
        "    pub(super) fn link_may_see(",
        "\n    /// An event a linked peer sent",
    );
    let helpers = between(&data, "fn unmuted(record:", "\nfn matches_any(");
    let record = between(
        &data,
        "    pub(super) fn record(&self,",
        "\n    /// Whether `n` is a neighborhood",
    );
    let updates = read(neighbor.join("updates/mod.rs"));
    let mapping = between(
        &updates,
        "const RELEASE_ANNOUNCEMENT:",
        "\n/// The event kinds an update extension carries:",
    );
    let visibility_tests = manifest.join("visibility.rs");
    println!("cargo:rerun-if-changed={}", visibility_tests.display());
    fs::write(out.join("data.rs"), format!(
        "use nostr::Event;\nuse super::id::NeighborhoodId;\nuse super::store::Record;\n{provenance}\n\
        pub struct Neighbors {{ pub links: Option<super::link::Links>, pub records: Vec<Record> }}\n\
        impl Neighbors {{\n\
        // Fixture seam: replace host/store/radio lifecycle with in-memory records.\n\
        fn records(&self) -> Vec<Record> {{ self.records.clone() }}\n{record}\n{visibility}\n}}\n\
        {helpers}\n#[cfg(test)] #[path = {visibility_tests:?}] mod tests;\n"
    )).unwrap();
    let extensions = neighbor.join("extensions.rs");
    println!("cargo:rerun-if-changed={}", extensions.display());
    let id = neighbor.join("id.rs");
    println!("cargo:rerun-if-changed={}", id.display());
    fs::write(out.join("modules.rs"), format!(
        "pub mod runtime {{ use serde::{{Serialize, Deserialize}};\n{offer}\n{runtime_constants}\n\
        pub mod nap {{ pub mod neighbor {{ pub use crate::runtime::Offer; }} }}\n\
        // Only needed to typecheck unrelated store::napplet_key.\n\
        pub struct NappletIdentity {{ pub author: String, pub d_tag: String }}\n}}\n\
        pub mod nsite {{ {nsite_constants} }}\n\
        pub mod nearby {{ {reach} }}\n\
        #[path = {id:?}] pub mod id;\n\
        #[path = {:?}] pub mod link;\n\
        #[path = {:?}] pub mod store;\n\
        #[path = {extensions:?}] pub mod extensions;\n\
        pub mod updates {{ use crate::runtime as myco_napplet_runtime; use crate::nsite as nsite_deck;\n\
        use super::extensions::{{MYCO_RELEASE, NAPPLET_UPDATES, NSITE_UPDATES}};\n{mapping}\n}}\n\
        // Isolated extraction leaves production helpers unused outside fixture tests.\n\
        #[allow(dead_code)] #[path = {:?}] pub mod data;\n",
        out.join("link.rs"), out.join("store.rs"), out.join("data.rs")
    )).unwrap();
}
