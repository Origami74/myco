use std::{env, fs, path::PathBuf};
fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let path = root.join("src/nap/encrypted.rs");
    println!("cargo:rerun-if-changed={}", path.display());
    let source = fs::read_to_string(path).unwrap();
    let start = source.find("fn looks_like_nip44(").unwrap();
    let end = source[start..].find("\n}\n").unwrap() + start + 3;
    let tests = root.join("tests/nip44_shape/mod.rs");
    println!("cargo:rerun-if-changed={}", tests.display());
    let code = format!("#[cfg(test)]\nmod encrypted {{\nuse base64::Engine as _;\n{}\n#[path = {:?}]\nmod shape_tests;\n}}\n", &source[start..end], tests);
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("exact.rs"),
        code,
    )
    .unwrap();
}
