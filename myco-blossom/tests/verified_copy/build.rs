use std::{env, fs, path::PathBuf};

fn function(source: &str, start: &str) -> String {
    let from = source.find(start).expect(start);
    let body = source[from..].find('{').unwrap() + from;
    let mut depth = 0;
    for (i, byte) in source.bytes().enumerate().skip(body) {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return source[from..=i].to_owned();
                }
            }
            _ => {}
        }
    }
    panic!("unterminated function");
}

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../../..");
    let release = root.join("myco-core/src/release_apk.rs");
    let store = root.join("myco-blossom/src/lib.rs");
    let helper = root.join("myco-blossom/src/verified_copy.rs");
    for path in [&release, &store, &helper] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let mut output = function(
        &fs::read_to_string(release).unwrap(),
        "pub async fn export(",
    );
    let store = fs::read_to_string(store).unwrap();
    if store.contains("pub fn copy_verified_to(") {
        output.push_str("\nimpl FsBlobStore {\n");
        output.push_str(&function(&store, "pub fn copy_verified_to("));
        output.push_str("\n}\n");
    }
    if helper.exists() {
        output.push_str(&format!("\n#[path = {:?}]\nmod verified_copy;\n", helper));
    }
    fs::write(
        PathBuf::from(env::var("OUT_DIR").unwrap()).join("export.rs"),
        output,
    )
    .unwrap();
}
