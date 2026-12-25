//! Two devices in one session see the same events once, also when one of them loses its connection in a turn.

use std::future::Future;
use std::time::Duration;

use serde_json::{json, Value};

use crate::support::{command, gseq, rpc_call, Chat, FakeModel, TestServer, WsConn};

fn count(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event["type"] == kind).count()
}

/// A device gets a few fields more than the store keeps, such as the text of a stored file.
fn assert_stored(event: &Value, record: &Value) {
    match record.as_object() {
        Some(fields) => fields.iter().for_each(|(name, value)| assert_stored(&event[name], value)),
        None => assert_eq!(event, record, "the store has another value"),
    }
}

/// The sender starts a turn that reads marker.txt, and loses its connection as soon as the turn runs. It comes back
/// on another connection that said hello. Returns the events of the turn, after it has compared the ones of the
/// sender, of the observer and of the store.
pub async fn lose_the_connection(
    mut sender: Chat,
    observer: &mut Chat,
    back: impl Future<Output = WsConn>,
) -> Vec<Value> {
    let start = gseq(&sender.cursor);
    let turn = json!({
        "session_id": sender.session_id,
        "content": [{"type": "text", "text": "Read marker.txt using the read tool (or h.read via run_code) exactly once and reply only its contents. Do not run commands or write files."}],
        "skip_prefetch": true,
        "command": command(),
    });
    let accepted = sender.call("turn.send", turn.clone()).await;
    let mut seen = sender.events_until("run.started").await;
    let Chat { ws, session_id, cursor, .. } = sender;
    // Without a word to the server, as a network that breaks down.
    drop(ws);

    let mut ws = back.await;
    let (running, before) = rpc_call(&mut ws, "again", "turn.send", turn.clone()).await;
    assert_eq!(running["result"], accepted, "the command did not find the turn that it started");
    assert!(!before.iter().any(|frame| frame["method"] == "event"), "{before:?}");
    // A permission would mean that the model did something else.
    let online = observer.finish("reject").await.events;

    let mut sender = Chat::follow(ws, &session_id, Some(cursor)).await;
    let missed = sender.take_queued_events();
    assert!(!missed.is_empty(), "the turn ended before the connection was lost");
    seen.extend(missed);
    assert_eq!(seen, online, "the two devices saw different events");
    let places: Vec<u64> = seen.iter().map(gseq).collect();
    assert!(places.is_sorted_by(|a, b| a < b), "{places:?}");
    assert_eq!((count(&seen, "run.started"), count(&seen, "run.finished"), count(&seen, "run.failed")), (1, 1, 0));

    assert_eq!(sender.call("turn.send", turn).await, accepted, "the same command got another answer");
    let history = json!({"session_id": session_id, "after_seq": "0", "limit": 500});
    let history = sender.call("session.events", history).await;
    // The history came after the command on the same connection, so an event of a second turn would be here.
    assert_eq!(sender.take_queued_events(), Vec::<Value>::new());
    let records = history["events"].as_array().unwrap();
    assert_eq!(count(records, "run.started"), 1);
    let stored: Vec<_> = records.iter().filter(|record| gseq(record) > start).collect();
    assert_eq!(stored.len(), seen.len(), "the devices missed an event");
    seen.iter().zip(stored).for_each(|(event, record)| assert_stored(event, record));
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_that_loses_its_connection_sees_every_event_once() {
    let server = TestServer::start(None).await;
    let mut desktop = server.chat("desktop", "vanilla_classic").await;
    std::fs::write(server.workspace(&desktop).join("marker.txt"), "offline-marker").unwrap();
    let phone = Chat::follow(server.connect("phone").await, &desktop.session_id, None).await;
    let read = server.model.call("read", json!({"path": "marker.txt"}));
    server.model.push_events(vec![read, FakeModel::calls_end()], Duration::from_millis(75));
    server.model.push_text(&["offline-marker"]);
    let events = lose_the_connection(phone, &mut desktop, server.connect("phone")).await;
    assert_eq!(server.model.take_requests().len(), 2, "one for the tool and one for the answer");
    let done = |event: &&Value| event["type"] == "tool.state" && event["data"]["state"] == "completed";
    assert_eq!(events.iter().filter(done).count(), 1);
}
