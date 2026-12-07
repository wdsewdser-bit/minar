use super::*;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
};

#[tokio::test]
async fn hot_go_does_not_serve_http_until_activated() {
    let state = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(state.path())).unwrap();
    let server = Server::new(
        store,
        auth::Allowlist::new(vec!["localhost".into()], vec![]).unwrap(),
    )
    .unwrap();
    let (bound, port) = oneshot::channel();
    let (go, activation) = oneshot::channel();
    let (stop, shutdown) = oneshot::channel();
    let running = tokio::spawn(server.serve_lan_after_go(
        0,
        vec![],
        |address| {
            let _ = bound.send(address);
        },
        async move { activation.await.map_err(std::io::Error::other) },
        || {},
        async move {
            let _ = shutdown.await;
        },
    ));
    let address = port.await.unwrap();
    let mut http = tokio::net::TcpStream::connect(address).await.unwrap();
    http.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), http.read_to_end(&mut response))
            .await
            .is_err(),
        "a bound port served before GO"
    );
    assert!(response.is_empty());
    go.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), http.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200"));
    stop.send(()).unwrap();
    running.await.unwrap().unwrap();
}
