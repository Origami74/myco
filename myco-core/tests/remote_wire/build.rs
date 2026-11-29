use std::{env, fs, path::PathBuf};

fn main() {
    let source = PathBuf::from("../../src/remote_backend.rs");
    println!("cargo:rerun-if-changed={}", source.display());
    let source = fs::read_to_string(source).unwrap();
    let event = source
        .split("let id = event.id.to_hex();")
        .nth(1)
        .unwrap()
        .split("if sink.send(Message::Text(frame))")
        .next()
        .unwrap();
    let query = source
        .split("next_sub += 1;")
        .nth(1)
        .unwrap()
        .split("if sink.send(Message::Text(frame))")
        .next()
        .unwrap();
    let close = source
        .split("let close = ")
        .nth(1)
        .unwrap()
        .split("if sink.send(Message::Text(close))")
        .next()
        .unwrap();
    let wire = PathBuf::from("../../src/remote_wire.rs");
    println!("cargo:rerun-if-changed={}", wire.display());
    let module = if wire.exists() {
        format!(
            "#[path = {:?}] mod remote_wire;",
            fs::canonicalize(wire).unwrap()
        )
    } else {
        String::new()
    };
    fs::write(PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("outgoing.rs"), format!(
        "{module}\n#[allow(clippy::boxed_local, clippy::let_and_return)]\nfn event_frame(event: Box<nostr::Event>) -> String {{ {event} frame }}\n#[allow(clippy::let_and_return)]\nfn query_frame(sub_id: String, filters: Vec<nostr::Filter>) -> String {{ {query} frame }}\n#[allow(clippy::let_and_return)]\nfn close_frame(done: String) -> String {{ let close = {close} close }}"
    )).unwrap();
}
