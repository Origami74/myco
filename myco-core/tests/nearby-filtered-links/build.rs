use std::{env, fs, path::PathBuf};

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let neighbor = manifest.join("../../src/neighbor").canonicalize().unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let source = neighbor.join("link.rs");
    let tests = manifest.join("regression.rs");
    for path in [&source, &neighbor.join("id.rs"), &tests] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    // Compile the entire current source, including its existing unit tests.
    // Append a child test module solely to access private fixture fields.
    let mut link = fs::read_to_string(&source).unwrap();
    for signature in [
        "pub fn ephemeral(&self) -> Vec<Link>",
        "pub fn ephemeral_with(&self, device: &str) -> Option<Link>",
    ] {
        assert_eq!(link.matches(signature).count(), 1, "source shape changed");
    }
    link.push_str(&format!(
        "\n#[cfg(test)]\n#[path = {:?}]\nmod filtered_snapshots_regression;\n",
        tests
    ));
    fs::write(out.join("link.rs"), link).unwrap();
    let nearby = neighbor.join("nearby.rs");
    println!("cargo:rerun-if-changed={}", nearby.display());
    let nearby = fs::read_to_string(nearby).unwrap();
    let marker = "#[derive(Debug, Clone, Copy, PartialEq, Eq)]\npub enum Reach {";
    assert_eq!(nearby.matches(marker).count(), 1, "Reach shape changed");
    let start = nearby.find(marker).unwrap();
    let end = start + nearby[start..].find("\n}").unwrap() + 2;
    let reach = &nearby[start..end];
    fs::write(
        out.join("modules.rs"),
        format!(
            "pub mod nearby {{\n{reach}\n}}\n#[path = {:?}] pub mod id;\n#[path = {:?}] pub mod link;\n",
            neighbor.join("id.rs"),
            out.join("link.rs")
        ),
    )
    .unwrap();
}
