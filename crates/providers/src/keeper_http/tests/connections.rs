//! Which connection the next request goes out on.

use super::*;
use crate::stream::{ClientOptions, ReqwestTransport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

const HEAD: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";

async fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/responses", listener.local_addr().unwrap());
    (listener, url)
}

/// Reads one request; false if the client closed the connection instead.
async fn read_request(socket: &mut TcpStream) -> bool {
    let mut request = Vec::new();
    // The body of every request here is `{}`.
    while !request.ends_with(b"\r\n\r\n{}") {
        match socket.read_buf(&mut request).await {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
    }
    true
}

async fn send_event(socket: &mut TcpStream, event: Value) {
    let event = format!("data: {event}\n\n");
    socket.write_all(format!("{:x}\r\n{event}\r\n", event.len()).as_bytes()).await.unwrap();
}

/// The turn engine opens a request like this, with a keeper and without one.
async fn open(url: &str, keeper: Option<&Arc<HttpStreamHub>>, transport: &Arc<dyn HttpTransport>) -> ModelStream {
    let spec = HttpRequestSpec { url: url.to_owned(), headers: vec![], body: RequestBody::new(&json!({})) };
    let decoder = NativeDecoderSpec::Responses { quota_bucket_id: "test".into(), read_openai_cache_writes: false };
    let request = NativeRequest::new(spec, decoder);
    let cancel = CancellationToken::new();
    match keeper {
        Some(hub) => {
            let context = stream_context(Arc::clone(hub) as Arc<dyn KeeperHttpClient>);
            open_keeper_model_stream(context, request, cancel).await.unwrap()
        }
        None => request.open(Arc::clone(transport), cancel).await.unwrap(),
    }
}

fn direct_transport() -> Arc<dyn HttpTransport> {
    let options = ClientOptions { loopback: true, ..ClientOptions::new(Duration::from_secs(10)) };
    Arc::new(ReqwestTransport::with_options(options))
}

/// The reader stops at the last event of an answer, which arrives before the end of the body.
#[tokio::test]
async fn the_connection_of_a_complete_answer_serves_the_next_request() {
    for with_keeper in [false, true] {
        let (listener, url) = listen().await;
        let connections = Arc::new(AtomicU64::new(0));
        let body_ends = Arc::new(Semaphore::new(0));
        let (accepted, may_end) = (Arc::clone(&connections), Arc::clone(&body_ends));
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                accepted.fetch_add(1, Ordering::SeqCst);
                let may_end = Arc::clone(&may_end);
                tokio::spawn(async move {
                    while read_request(&mut socket).await {
                        socket.write_all(HEAD.as_bytes()).await.unwrap();
                        let response = json!({"id": "resp", "status": "completed", "output": []});
                        send_event(&mut socket, json!({"type": "response.completed", "response": response})).await;
                        may_end.acquire().await.unwrap().forget();
                        let _ = socket.write_all(b"0\r\n\r\n").await;
                    }
                });
            }
        });

        let (hub, transport) = (Arc::new(HttpStreamHub::new(None)), direct_transport());
        for requests in 1.. {
            let mut stream = open(&url, with_keeper.then_some(&hub), &transport).await;
            while !matches!(next_ev(&mut stream).await.unwrap().unwrap(), ModelEvent::Finished { .. }) {}
            drop(stream);
            tokio::time::sleep(Duration::from_millis(20)).await;
            body_ends.add_permits(1);
            tokio::time::sleep(Duration::from_millis(20)).await;
            if connections.load(Ordering::SeqCst) < requests {
                break;
            }
            assert!(requests < 30, "every request opened a connection of its own; keeper: {with_keeper}");
        }
    }
}

/// Output that nobody reads is still paid for.
#[tokio::test]
async fn an_answer_that_is_given_up_halfway_is_not_read_on() {
    for with_keeper in [false, true] {
        let (listener, url) = listen().await;
        let closed = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(read_request(&mut socket).await);
            socket.write_all(HEAD.as_bytes()).await.unwrap();
            send_event(&mut socket, json!({"type": "response.output_text.delta", "delta": "one"})).await;
            !read_request(&mut socket).await
        });

        let (hub, transport) = (Arc::new(HttpStreamHub::new(None)), direct_transport());
        let mut stream = open(&url, with_keeper.then_some(&hub), &transport).await;
        assert!(matches!(next_ev(&mut stream).await, Some(Ok(ModelEvent::TextDelta { .. }))));
        drop(stream);
        let closed = tokio::time::timeout(Duration::from_secs(2), closed).await;
        assert!(closed.expect("the connection stays open").unwrap(), "keeper: {with_keeper}");
    }
}
