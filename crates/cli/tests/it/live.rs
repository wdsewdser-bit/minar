//! Against the real command line tools and their accounts. Ignored, because they need a login and use quota:
//! cargo test --locked -p harness-cli --test it -- --ignored --nocapture live::

mod agy;
mod claude;
#[cfg(windows)]
mod shutdown;

use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use harness_cli::config::{AppConfig, ProviderConfig};
use harness_store::Store;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

use crate::support::{cmd_env, rpc_call, rpc_result, WsConn};

/// Every tier uses this model of the only provider.
fn config(provider: &str, model: &str) -> AppConfig {
    let only = ProviderConfig {
        id: provider.to_owned(),
        kind: provider.to_owned(),
        base_url: format!("cli://{provider}"),
        api_key_env: String::new(),
        models: vec![model.to_owned()],
        ..ProviderConfig::default()
    };
    let mut config = AppConfig { providers: vec![only], ..AppConfig::default() };
    let tiers = &mut config.tiers;
    for tier in [&mut tiers.low, &mut tiers.med, &mut tiers.high, &mut tiers.xhigh] {
        tier.primary.provider_id = provider.to_owned();
        tier.primary.model_id = model.to_owned();
    }
    config
}

fn workspace_of(store: &Store, session_id: &str) -> PathBuf {
    let sql = "SELECT w.path_display FROM session s JOIN workspace w ON w.id = s.workspace_id WHERE s.id=?1";
    let path = store.read_with(|c| Ok(c.query_row(sql, [session_id], |row| row.get::<_, String>(0))?));
    PathBuf::from(path.unwrap())
}

/// A new session and the connection on which its events come.
struct Chat {
    ws: WsConn,
    session_id: String,
    /// Frames that came before a reply and were not looked at yet.
    queued: Vec<Value>,
    permissions: usize,
}

impl Chat {
    async fn open(mut ws: WsConn, name: &str, tier: &str) -> Self {
        let client = json!({
            "client": {"name": name, "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": name,
        });
        rpc_result(&mut ws, "init", "initialize", client).await;
        let session = json!({
            "workspace_id": name,
            "title": name,
            "baseline_tier": tier,
            "policy_id": "default",
            "command": cmd_env("cmd-create"),
        });
        let created = rpc_result(&mut ws, "create", "session.create", session).await;
        let session_id = created["session_id"].as_str().unwrap().to_owned();
        let events = json!({"session_ids": [session_id], "include_global": false, "mode": "baseline"});
        rpc_result(&mut ws, "subscribe", "event.subscribe", events).await;
        Self { ws, session_id, queued: Vec::new(), permissions: 0 }
    }

    /// The result of a call that must succeed; the events before it stay readable.
    async fn call(&mut self, id: &str, method: &str, params: Value) -> Value {
        let (reply, before) = rpc_call(&mut self.ws, id, method, params).await;
        self.queued.extend(before);
        assert!(reply["error"].is_null(), "{method}: {reply}");
        reply["result"].clone()
    }

    async fn send(&mut self, id: &str, delivery: &str, prompt: &str) {
        let turn = json!({
            "session_id": self.session_id,
            "content": [{"type": "text", "text": prompt}],
            "delivery": delivery,
            "skip_prefetch": true,
            "command": cmd_env(&format!("cmd-{id}")),
        });
        self.call(id, "turn.send", turn).await;
    }

    async fn allow(&mut self, request: &Value, decision: &str) {
        self.permissions += 1;
        let id = format!("permission-{}", self.permissions);
        let reply = json!({
            "permission_id": request["permission_id"],
            "decision": decision,
            "command": cmd_env(&format!("cmd-{id}")),
        });
        self.call(&id, "permission.reply", reply).await;
    }

    /// Type and data of the next events. Dropping the future loses none.
    async fn events(&mut self) -> Vec<(String, Value)> {
        while self.queued.is_empty() {
            match tokio::time::timeout(Duration::from_secs(45), self.ws.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => self.queued.push(serde_json::from_str(&text).unwrap()),
                Ok(Some(Ok(_))) => {}
                other => panic!("no event came: {other:?}"),
            }
        }
        std::mem::take(&mut self.queued).iter().flat_map(event_records).collect()
    }
}

fn event_records(frame: &Value) -> Vec<(String, Value)> {
    let params = &frame["params"];
    let events: &[Value] = match frame["method"].as_str() {
        Some("event") => std::slice::from_ref(params),
        Some("event.batch") => params["events"].as_array().or(params["items"].as_array()).map_or(&[], Vec::as_slice),
        _ => &[],
    };
    let record = |event: &Value| {
        let data = event.get("data").or_else(|| event.get("payload")).unwrap_or(event);
        (event["type"].as_str().unwrap_or("").to_owned(), data.clone())
    };
    events.iter().map(record).collect()
}
