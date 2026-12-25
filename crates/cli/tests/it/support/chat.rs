//! A session as one device sees it: its calls, and the events in the order in which they came.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

use super::{command, hello, rpc_call, rpc_result, WsConn};

/// Only a hang takes this long.
const FRAME_LIMIT: Duration = Duration::from_secs(60);

pub struct Chat {
    pub ws: WsConn,
    pub session_id: String,
    /// Where the events go on after a lost connection: after the last one that was read.
    pub cursor: Value,
    /// Frames that came while the device waited for something else.
    queued: VecDeque<Value>,
}

/// What a device saw of a turn.
#[derive(Default)]
pub struct Turn {
    pub events: Vec<Value>,
    /// The answer while it grew.
    pub live: Vec<Value>,
}

impl Turn {
    /// The events of this type.
    pub fn all(&self, kind: &str) -> Vec<&Value> {
        self.events.iter().filter(|event| event["type"] == kind).collect()
    }

    /// The finished answer of the model.
    pub fn answer(&self) -> &Value {
        let answer = |event: &&Value| event["type"] == "message.finalized" && event["data"]["role"] == "assistant";
        self.events.iter().rfind(answer).expect("an answer")
    }
}

/// The place of an event in the log of the server.
pub fn gseq(event: &Value) -> u64 {
    event["gseq"].as_str().unwrap().parse().unwrap()
}

impl Chat {
    /// In a new session. The workspace has the name of the device.
    pub async fn open(mut ws: WsConn, name: &str, tier: &str) -> Self {
        hello(&mut ws, name).await;
        Self::create(ws, name, tier).await
    }

    /// In a new session, on a connection that said hello.
    pub async fn create(ws: WsConn, name: &str, tier: &str) -> Self {
        let session = json!({
            "workspace_id": name,
            "title": name,
            "baseline_tier": tier,
            "policy_id": "default",
            "command": command(),
        });
        Self::create_with(ws, session).await
    }

    /// In a new session with these parameters of session.create.
    pub async fn create_with(mut ws: WsConn, session: Value) -> Self {
        let created = rpc_result(&mut ws, "create", "session.create", session).await;
        Self::follow(ws, created["session_id"].as_str().unwrap(), None).await
    }

    /// In a session that is there already. With a cursor its events go on from there.
    pub async fn follow(ws: WsConn, session_id: &str, cursor: Option<Value>) -> Self {
        let mut chat = Self { ws, session_id: session_id.to_owned(), cursor: Value::Null, queued: VecDeque::new() };
        let mut params = json!({"session_ids": [session_id], "include_global": false, "mode": "baseline"});
        if let Some(cursor) = cursor {
            params["mode"] = json!("resume");
            params["cursor"] = cursor;
        }
        chat.call("event.subscribe", params).await;
        let mut before = VecDeque::new();
        let synced = loop {
            let frame = chat.frame().await;
            if frame["method"] == "subscription.synced" {
                break frame["params"].clone();
            }
            before.push_back(frame);
        };
        before.append(&mut chat.queued);
        chat.queued = before;
        chat.cursor = json!({
            "subscription_key": synced["subscription_key"],
            "log_epoch": synced["log_epoch"],
            "gseq": synced["gseq"],
        });
        chat
    }

    /// The whole reply. The frames before it stay readable.
    pub async fn try_call(&mut self, method: &str, params: Value) -> Value {
        let (reply, before) = rpc_call(&mut self.ws, method, method, params).await;
        self.queued.extend(before);
        reply
    }

    /// The result of a call that must succeed.
    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        let reply = self.try_call(method, params).await;
        assert!(reply["error"].is_null(), "{method}: {reply}");
        reply["result"].clone()
    }

    /// The error code of a call that must fail.
    pub async fn refused(&mut self, method: &str, params: Value) -> i64 {
        let reply = self.try_call(method, params).await;
        reply["error"]["code"].as_i64().unwrap_or_else(|| panic!("{method} did not fail: {reply}"))
    }

    /// The next frame. Dropping the future loses none.
    pub async fn frame(&mut self) -> Value {
        let frame = match self.queued.pop_front() {
            Some(frame) => frame,
            None => loop {
                match tokio::time::timeout(FRAME_LIMIT, self.ws.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => break serde_json::from_str(&text).unwrap(),
                    Ok(Some(Ok(_))) => {}
                    other => panic!("no frame came: {other:?}"),
                }
            },
        };
        if frame["method"] == "event" && frame["params"]["gseq"].is_string() {
            self.cursor["gseq"] = frame["params"]["gseq"].clone();
        }
        frame
    }

    /// Type and data of the next event. Dropping the future loses none.
    pub async fn event(&mut self) -> (String, Value) {
        loop {
            let mut frame = self.frame().await;
            if frame["method"] == "event" {
                let event = &mut frame["params"];
                return (event["type"].as_str().unwrap().to_owned(), event["data"].take());
            }
        }
    }

    /// The events up to the first of this type.
    pub async fn events_until(&mut self, kind: &str) -> Vec<Value> {
        let mut events = Vec::new();
        loop {
            let mut frame = self.frame().await;
            if frame["method"] == "event" {
                let event = frame["params"].take();
                let last = event["type"] == kind;
                events.push(event);
                if last {
                    return events;
                }
            }
        }
    }

    /// The frames that came before a reply and were not looked at yet.
    pub fn take_queued(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.queued).into()
    }

    /// The events among them.
    pub fn take_queued_events(&mut self) -> Vec<Value> {
        let events = self.take_queued().into_iter().filter(|frame| frame["method"] == "event");
        events.map(|mut frame| frame["params"].take()).collect()
    }

    pub async fn send(&mut self, prompt: &str) {
        self.send_with(prompt, json!({})).await;
    }

    /// The options are more fields of the call turn.send.
    pub async fn send_with(&mut self, prompt: &str, options: Value) {
        let mut turn = json!({
            "session_id": self.session_id,
            "content": [{"type": "text", "text": prompt}],
            "command": command(),
        });
        turn.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        self.call("turn.send", turn).await;
    }

    /// Answers a request for a permission: once, always or reject.
    pub async fn decide(&mut self, request: &Value, decision: &str) {
        let reply = json!({
            "permission_id": request["permission_id"],
            "decision": decision,
            "command": command(),
        });
        let decided = self.call("permission.reply", reply).await;
        assert_eq!(decided["status"], "applied", "{decided}");
    }

    /// Reads to the end of the turn. All permissions that it asks for get this decision.
    pub async fn finish(&mut self, decision: &str) -> Turn {
        let mut turn = Turn::default();
        loop {
            let mut frame = self.frame().await;
            let params = frame["params"].take();
            if frame["method"] == "stream.snapshot" {
                turn.live.push(params);
            } else if frame["method"] == "event" {
                if params["type"] == "permission.requested" {
                    self.decide(&params["data"], decision).await;
                }
                let ended = params["type"] == "run.finished";
                turn.events.push(params);
                if ended {
                    return turn;
                }
            }
        }
    }

    /// A whole turn, which gets every permission that it asks for.
    pub async fn turn(&mut self, prompt: &str) -> Turn {
        self.send(prompt).await;
        self.finish("once").await
    }

    /// Changes features of this session only.
    pub async fn set_features(&mut self, patch: Value) {
        let params = json!({"scope": "session", "id": self.session_id, "patch": patch, "command": command()});
        self.call("features.set", params).await;
    }

    /// The features that count for this session.
    pub async fn features(&mut self) -> Value {
        let params = json!({"scope": "session", "id": self.session_id});
        self.call("features.get", params).await["features"].clone()
    }

    /// The session as a page asks for it: summary, timeline or tower.
    pub async fn view(&mut self, include: &str) -> Value {
        self.call("session.get", json!({"session_id": self.session_id, "include": include})).await
    }

    /// Changes the settings of the session.
    pub async fn update(&mut self, patch: Value) {
        let params = json!({
            "session_id": self.session_id,
            "expected_seq": self.view("summary").await["view_revision"],
            "patch": patch,
            "command": command(),
        });
        self.call("session.update", params).await;
    }
}
