use super::*;

#[tokio::test]
async fn a_transport_error_names_its_cause_and_hides_the_query() {
    let refused = crate::free_port::free_port();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let breaks_off = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut peer, _) = listener.accept().await.unwrap();
        let _ = peer.read(&mut [0u8; 4096]).await;
        peer.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npart").await.unwrap();
    });
    let transport =
        ReqwestTransport::with_options(ClientOptions { loopback: true, ..ClientOptions::new(Duration::from_secs(10)) });
    let post = |port: u16| {
        let url = format!("http://127.0.0.1:{port}/v1/messages?key=secret-in-query");
        transport.post_sse(
            HttpRequestSpec { url, headers: vec![], body: RequestBody::new(&json!({})) },
            CancellationToken::new(),
        )
    };

    let Err(HttpTransportError::Transport { message, retryable: true }) = post(refused).await else {
        panic!("nobody listens there")
    };
    assert!(message.contains("os error"), "the system's own reason is missing: {message}");
    assert!(message.contains(&format!("127.0.0.1:{refused}/v1/messages")), "{message}");
    assert!(!message.contains("secret-in-query"), "{message}");

    let mut body = post(breaks_off).await.expect("status 200").stream;
    let err = loop {
        match std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await.expect("the body is incomplete") {
            Ok(_) => {}
            Err(err) => break err,
        }
    };
    server.await.unwrap();
    let ProviderError::Transport { message, retryable: true } = err else { panic!("{err:?}") };
    let layers = message.split(": ").count();
    assert!(layers > 2, "only the outermost layer is there: {message}");
}
