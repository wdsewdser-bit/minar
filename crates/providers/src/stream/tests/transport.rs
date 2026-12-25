use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A peer that reads one request, sends `answer` and closes the connection.
async fn answers_once(answer: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = socket.read(&mut [0u8; 4096]).await;
        socket.write_all(answer.as_bytes()).await.unwrap();
    });
    (port, peer)
}

async fn post(port: u16) -> Result<HttpSseResponse, HttpTransportError> {
    let options = ClientOptions { loopback: true, ..ClientOptions::new(Duration::from_secs(10)) };
    let request = HttpRequestSpec {
        url: format!("http://127.0.0.1:{port}/v1/messages?key=secret-in-query"),
        headers: vec![("authorization".into(), "Bearer sk-secret".into()), ("x-api-key".into(), "key-secret".into())],
        body: RequestBody::new(&json!({})),
    };
    ReqwestTransport::with_options(options).post_sse(request, CancellationToken::new()).await
}

#[tokio::test]
async fn a_transport_error_names_its_cause_and_hides_the_query() {
    let refused = crate::free_port::free_port();
    let Err(HttpTransportError::Transport { message, retryable: true }) = post(refused).await else {
        panic!("nobody listens there")
    };
    assert!(message.contains("os error"), "the system's own reason is missing: {message}");
    assert!(message.contains(&format!("127.0.0.1:{refused}/v1/messages")), "{message}");
    assert!(!message.contains("secret-in-query"), "{message}");

    let (breaks_off, peer) = answers_once("HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npart").await;
    let mut body = post(breaks_off).await.expect("status 200").stream;
    let err = loop {
        match std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await.expect("the body is incomplete") {
            Ok(_) => {}
            Err(err) => break err,
        }
    };
    peer.await.unwrap();
    let ProviderError::Transport { message, retryable: true } = err else { panic!("{err:?}") };
    let layers = message.split(": ").count();
    assert!(layers > 2, "only the outermost layer is there: {message}");
}

#[tokio::test]
async fn a_refusal_does_not_repeat_the_credentials_of_the_request() {
    let (port, peer) = answers_once(
        "HTTP/1.1 401 Unauthorized\r\nretry-after: 2\r\nconnection: close\r\n\r\nno account for sk-secret or key-secret",
    )
    .await;
    let Err(HttpTransportError::Status(refusal)) = post(port).await else { panic!("status 401") };
    peer.await.unwrap();
    let body = "no account for [REDACTED] or [REDACTED]".to_owned();
    assert_eq!(refusal, HttpStatusFailure { status: 401, retry_after_ms: Some(2_000), body });
}
