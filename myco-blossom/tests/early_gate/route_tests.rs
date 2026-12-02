use super::*;
use axum::body::Body;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

async fn upload_control(
    peer: &str,
    allowed: bool,
    size: usize,
    limit: usize,
) -> (Response, Arc<crate::FsBlobStore>) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "blossom-early-control-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let store = Arc::new(crate::FsBlobStore::open(&dir).unwrap());
    let app = Router::new()
        .route("/upload", put(upload).layer(DefaultBodyLimit::max(limit)))
        .with_state(BlossomState {
            store: store.clone(),
            access: Some(Arc::new(move |_, op| {
                assert_eq!(op, BlobOp::Write);
                allowed
            })),
            precompressed: None,
        });
    let mut request = axum::http::Request::builder()
        .method("PUT")
        .uri("/upload")
        .body(Body::from(vec![b'x'; size]))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    (app.oneshot(request).await.unwrap(), store)
}

#[tokio::test]
async fn allowed_mesh_upload_preserves_descriptor_and_storage() {
    let (response, store) = upload_control("192.0.2.1:1234", true, 8, 8).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    let descriptor: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(descriptor["size"], 8);
    assert_eq!(
        store
            .get(descriptor["sha256"].as_str().unwrap())
            .await
            .unwrap()
            .unwrap(),
        b"xxxxxxxx"
    );
}

#[tokio::test]
async fn loopback_upload_bypasses_denied_gate() {
    for peer in ["127.0.0.1:1234", "[::1]:1234"] {
        let (response, store) = upload_control(peer, false, 8, 8).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(store.stats().count, 1);
    }
}

#[tokio::test]
async fn authorized_uploads_still_enforce_route_body_limit() {
    for (peer, allowed) in [("192.0.2.1:1234", true), ("127.0.0.1:1234", false)] {
        let (response, store) = upload_control(peer, allowed, 9, 8).await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            body.as_ref(),
            b"Failed to buffer the request body: length limit exceeded"
        );
        assert_eq!(store.stats().count, 0);
    }
}

#[tokio::test]
async fn denied_oversized_upload_returns_forbidden_not_body_limit() {
    let (response, store) = upload_control("192.0.2.1:1234", false, 9, 8).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(store.stats().count, 0);
}

#[tokio::test]
async fn denied_upload_does_not_poll_body() {
    let dir = std::env::temp_dir().join(format!("blossom-early-denied-{}", std::process::id()));
    let store = Arc::new(crate::FsBlobStore::open(&dir).unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let gate_calls = calls.clone();
    let access: AccessFn = Arc::new(move |ip, op| {
        assert_eq!(ip, "192.0.2.1".parse::<IpAddr>().unwrap());
        assert_eq!(op, BlobOp::Write);
        gate_calls.fetch_add(1, Ordering::SeqCst);
        false
    });
    let polls = Arc::new(AtomicUsize::new(0));
    let body_polls = polls.clone();
    let stream = futures_util::stream::poll_fn(move |_| {
        body_polls.fetch_add(1, Ordering::SeqCst);
        std::task::Poll::Ready(Some(Ok::<_, std::io::Error>(Bytes::from_static(b"denied"))))
    })
    .take(1);
    use futures_util::StreamExt;
    let app = Router::new()
        .route(
            "/upload",
            put(upload).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .with_state(BlossomState {
            store: store.clone(),
            access: Some(access),
            precompressed: None,
        });
    let mut request = axum::http::Request::builder()
        .method("PUT")
        .uri("/upload")
        .body(Body::from_stream(stream))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo("192.0.2.1:1234".parse::<SocketAddr>().unwrap()));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        polls.load(Ordering::SeqCst),
        0,
        "denied upload must not poll its body"
    );
    assert_eq!(store.stats().count, 0);
}
