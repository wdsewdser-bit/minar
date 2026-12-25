//! The receive loop of a connection, without a socket.

use super::*;
use futures_util::stream;
use std::convert::Infallible;

fn request(id: &str, method: &str) -> Result<Message, Infallible> {
    Ok(Message::Text(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {}}).to_string().into()))
}

/// Stop matters most on a busy connection, so it may not wait until the requests behind it are taken.
#[tokio::test(start_paused = true)]
async fn a_stop_is_answered_while_the_request_queue_is_full() {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let allowlist = auth::Allowlist::new(vec!["localhost".into()], vec![]).unwrap();
    // The closed gate holds the stop back until the queue is full.
    let gate = crate::HotWriteGate::default();
    gate.close().await;
    let server = Server::new(store, allowlist).unwrap().with_hot_write_gate(gate.clone());
    let key = auth::random_secret().unwrap();
    server.auth.bootstrap(&key, auth::now_ms()).unwrap();
    let device = server.auth.by_token(&key, auth::now_ms()).unwrap();

    let frames =
        [request("stop", "turn.interrupt"), request("read-1", "session.list"), request("read-2", "session.list")];
    let source = stream::iter(frames).chain(stream::pending());
    let (initialized, frames_received) = (AtomicBool::new(true), AtomicU64::new(0));
    // The queue has one place, and nobody takes a request out of it.
    let (incoming, _requests) = mpsc::channel(1);
    let (outgoing, mut replies) = mpsc::channel(8);
    let receive = receive_requests(source, &server, &device, &initialized, &frames_received, incoming, outgoing);
    tokio::pin!(receive);
    tokio::select! {
        end = &mut receive => panic!("the loop ended: {end:?}"),
        () = async {
            while frames_received.load(Ordering::Relaxed) < 3 {
                tokio::task::yield_now().await;
            }
        } => {}
    }

    gate.reopen();
    let reply = tokio::select! {
        end = &mut receive => panic!("the loop ended: {end:?}"),
        reply = tokio::time::timeout(Duration::from_secs(60), replies.recv()) => reply.expect("the stop got no answer"),
    };
    assert_eq!(reply.unwrap()["id"], "stop");
}
