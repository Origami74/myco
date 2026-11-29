use std::{env, fs, path::PathBuf};

// Compile the actual receive expressions, without the FIPS/Android dependency
// graph. This is an executable source harness, not a source-pattern assertion.
fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    text.split_once(start)
        .expect(start)
        .1
        .split_once(end)
        .expect(end)
        .0
}

fn main() {
    println!("cargo:rerun-if-env-changed=MYCO_NEIGHBOR_SOURCE");
    let root = env::var_os("MYCO_NEIGHBOR_SOURCE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../../src/neighbor")
        });
    let service = fs::read_to_string(root.join("service.rs")).unwrap();
    let wire = fs::read_to_string(root.join("wire.rs")).unwrap();
    for file in ["service.rs", "wire.rs"] {
        println!("cargo:rerun-if-changed={}", root.join(file).display());
    }
    let receive = service.split_once("let Some(event) = msg").unwrap().1;
    let event = between(receive, ".and_then(|v| ", ".ok())");
    let filter = between(&service, ".filter_map(|v| ", ".ok())");
    let mut generated = format!(
        "use nostr::Event;\nuse serde::Deserialize as _;\n\
         pub fn service_event(v: &serde_json::Value) -> Result<nostr::Event, serde_json::Error> {{ {event} }}\n\
         pub fn service_filter(v: &serde_json::Value) -> Result<nostr::Filter, serde_json::Error> {{ {filter} }}\n"
    );
    let mut tail = wire.as_str();
    for name in ["pull_event", "follow_event"] {
        let (_, rest) = tail.split_once("if let Ok(e) = ").unwrap();
        let (expression, rest) = rest.split_once(" {").unwrap();
        generated.push_str(&format!("pub fn {name}(v: &serde_json::Value) -> Result<nostr::Event, serde_json::Error> {{ {expression} }}\n"));
        tail = rest;
    }
    fs::write(
        PathBuf::from(env::var("OUT_DIR").unwrap()).join("receive.rs"),
        generated,
    )
    .unwrap();
}
