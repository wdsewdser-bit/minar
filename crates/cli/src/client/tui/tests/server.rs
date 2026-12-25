//! The server at the other end of the client. It answers every call and keeps a record of it. It can
//! fail a call, hold its answer back and lose the connection.

use super::Driver;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::timeout,
};
use tokio_tungstenite::tungstenite::{
    handshake::server::{Request, Response},
    Message,
};

/// Much longer than any step takes on a busy machine, and shorter than the 30 s that a call waits for its answer.
const AT_ONCE: Duration = Duration::from_secs(15);

/// Fails when the client waits for an answer that does not come.
pub(in super::super) async fn at_once<T>(step: impl Future<Output = T>) -> T {
    timeout(AT_ONCE, step).await.expect("the client waits")
}

pub(in super::super) struct MockServer {
    address: String,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    record: Mutex<Record>,
    called: Notify,
    released: Notify,
    cut: Notify,
}

#[derive(Default)]
struct Record {
    sessions: Vec<String>,
    calls: Vec<(String, Value)>,
    failing: Option<&'static str>,
    held: Option<&'static str>,
    held_answers: Vec<Value>,
    down: bool,
}

impl MockServer {
    pub(in super::super) async fn start(sessions: &[&str]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let shared = Arc::new(Shared::default());
        shared.record().sessions = sessions.iter().map(|&id| id.to_owned()).collect();
        tokio::spawn(serve(listener, shared.clone()));
        Self { address, shared }
    }

    /// A client that shows the first session and has taken in all that the server sends at the start.
    pub(in super::super) async fn driver(&self) -> Driver {
        let mut driver = Driver::connect(&self.address, "tok", std::env::current_dir().unwrap()).await.unwrap();
        at_once(driver.receive()).await.unwrap();
        assert!(driver.state.synced);
        driver
    }

    /// The parameters of the calls of this method so far.
    pub(in super::super) fn calls(&self, method: &str) -> Vec<Value> {
        let record = self.shared.record();
        record.calls.iter().filter(|(called, _)| called == method).map(|(_, params)| params.clone()).collect()
    }

    /// Waits until this method is called for the first time.
    pub(in super::super) async fn called(&self, method: &str) {
        at_once(async {
            while self.calls(method).is_empty() {
                self.shared.called.notified().await;
            }
        })
        .await;
    }

    pub(in super::super) fn add_session(&self, id: &str) {
        self.shared.record().sessions.insert(0, id.to_owned());
    }

    /// Answers the calls of this method with an error from now on.
    pub(in super::super) fn fail(&self, method: &'static str) {
        self.shared.record().failing = Some(method);
    }

    /// Holds the answers to this method back until they are released.
    pub(in super::super) fn hold(&self, method: &'static str) {
        self.shared.record().held = Some(method);
    }

    pub(in super::super) fn release(&self) {
        self.shared.record().held = None;
        self.shared.released.notify_one();
    }

    /// Loses the connection. While the server is down it takes no other one.
    pub(in super::super) fn cut(&self) {
        self.shared.cut.notify_one();
    }

    pub(in super::super) fn set_down(&self, down: bool) {
        self.shared.record().down = down;
    }
}

impl Shared {
    fn record(&self) -> MutexGuard<'_, Record> {
        self.record.lock().unwrap()
    }
}

async fn serve(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let down = shared.record().down;
        if !down {
            connection(stream, &shared).await;
        }
    }
}

async fn connection(stream: TcpStream, shared: &Shared) {
    let accept = |_: &Request, mut response: Response| {
        response.headers_mut().insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
        Ok(response)
    };
    let Ok(mut socket) = tokio_tungstenite::accept_hdr_async(stream, accept).await else { return };
    loop {
        let messages = tokio::select! {
            () = shared.cut.notified() => return,
            () = shared.released.notified() => std::mem::take(&mut shared.record().held_answers),
            frame = socket.next() => {
                let Some(Ok(Message::Text(call))) = frame else { return };
                let messages = shared.record().answer(&serde_json::from_str(&call).unwrap());
                shared.called.notify_one();
                messages
            }
        };
        for message in messages {
            if socket.send(Message::Text(message.to_string().into())).await.is_err() {
                return;
            }
        }
    }
}

impl Record {
    /// What the server sends for this call now.
    fn answer(&mut self, call: &Value) -> Vec<Value> {
        let (method, params) = (call["method"].as_str().unwrap(), &call["params"]);
        self.calls.push((method.to_owned(), params.clone()));
        if self.failing == Some(method) {
            let error = json!({"code": -32000, "message": "this call fails"});
            return vec![json!({"jsonrpc": "2.0", "id": call["id"], "error": error})];
        }
        let mut messages = vec![json!({"jsonrpc": "2.0", "id": call["id"], "result": self.result(method, params)})];
        if method == "event.subscribe" {
            messages.push(json!({"jsonrpc": "2.0", "method": "subscription.synced", "params": {}}));
        }
        if self.held == Some(method) {
            self.held_answers.append(&mut messages);
        }
        messages
    }

    fn result(&mut self, method: &str, params: &Value) -> Value {
        match method {
            "initialize" => json!({"protocol_version": 1, "log_epoch": "epoch-1"}),
            "session.list" => {
                let item =
                    |id: &String| json!({"session_id": id, "title": id, "model": "mock", "baseline_tier": "med"});
                json!({"items": self.sessions.iter().map(item).collect::<Vec<_>>()})
            }
            "session.create" => {
                self.sessions.push("new".into());
                json!({"session_id": "new"})
            }
            "session.get" => json!({"session_id": params["session_id"], "view_revision": 1}),
            "turn.send" => json!({"input_id": "input-1"}),
            "message.content" => match (params["field"].as_str(), params["offset"].as_u64()) {
                (Some("reasoning"), Some(0)) => json!({"text": "第一段思考\n", "next_offset": 1}),
                (Some("reasoning"), _) => json!({"text": "第二段完整思考", "next_offset": null}),
                _ => json!({"text": "The whole text.", "next_offset": null}),
            },
            _ => json!({}),
        }
    }
}
