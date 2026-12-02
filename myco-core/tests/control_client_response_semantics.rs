//! Socket-level envelope compatibility tests for the control client.
#[path = "../src/control_client.rs"]
// The app uses the remaining commands; this target focuses on request envelopes.
#[allow(dead_code)]
mod control_client;

use control_client::ControlClient;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn response_envelopes_preserve_data_and_error_semantics() {
    let cases = [
        ("{\"status\":\"ok\"}\n", Ok(Value::Null)),
        ("{\"status\":\"ok\",\"data\":null}\n", Ok(Value::Null)),
        ("{\"status\":\"ok\",\"data\":false}\n", Ok(json!(false))),
        ("{\"status\":\"ok\",\"data\":42}\n", Ok(json!(42))),
        ("{\"status\":\"ok\",\"data\":\"text\"}\n", Ok(json!("text"))),
        (
            "{\"status\":\"ok\",\"data\":[1,{\"nested\":[true,null]}]}\n",
            Ok(json!([1,{"nested":[true,null]}])),
        ),
        (
            "  {\"status\":\"ok\",\"data\":{\"peers\":[]},\"extra\":true}  \n",
            Ok(json!({"peers":[]})),
        ),
        (
            "{\"status\":\"error\",\"message\":\"no such transport\",\"data\":{}}\n",
            Err("no such transport"),
        ),
        ("{\"status\":\"error\",\"message\":\"\"}\n", Err("")),
        ("{\"status\":\"error\"}\n", Err("unspecified error")),
        (
            "{\"status\":\"error\",\"message\":null}\n",
            Err("unspecified error"),
        ),
        (
            "{\"status\":\"error\",\"message\":17}\n",
            Err("unspecified error"),
        ),
        (
            "{\"status\":\"pending\"}\n",
            Err("unexpected status: Some(\"pending\")"),
        ),
        ("{\"status\":true}\n", Err("unexpected status: None")),
        ("{}\n", Err("unexpected status: None")),
        ("null\n", Err("unexpected status: None")),
        ("[]\n", Err("unexpected status: None")),
        ("42\n", Err("unexpected status: None")),
        ("\"ok\"\n", Err("unexpected status: None")),
        ("", Err("server closed the connection without a response")),
    ];
    for (i, (wire, expected)) in cases.into_iter().enumerate() {
        let actual = request_wire(i, wire).await;
        assert_eq!(actual, expected.map_err(str::to_owned), "wire={wire:?}");
    }
    let malformed = request_wire(100, "{not json}\n").await.unwrap_err();
    assert!(malformed.starts_with("bad response JSON: "), "{malformed}");
}

async fn request_wire(i: usize, wire: &str) -> Result<Value, String> {
    let dir = std::env::temp_dir().join(format!("myco-ctl-semantics-{}-{i}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("control.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let client = ControlClient::new(path.to_str().unwrap());
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut request = String::new();
        BufReader::new(reader)
            .read_line(&mut request)
            .await
            .unwrap();
        writer.write_all(wire.as_bytes()).await.unwrap();
    };
    let ((), result) = tokio::join!(server, client.request("show_peers", None));
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
    result
}
