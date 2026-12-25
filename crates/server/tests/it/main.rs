//! The server from outside: HTTP, WebSocket, devices and the replay of events.

mod attachments_http;
mod baselines;
mod claude_bridge_deps;
mod devices;
mod http;
mod lan_pairing;
mod loopback_defaults;
mod origins;
mod pages;
mod parallel_reads;
mod replay;
mod streaming;
mod web_only;
mod websocket;
mod websocket_access;
use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use futures_util::{SinkExt, StreamExt};
use harness_server::{
    auth::{self, Allowlist, Device, PairSource, TOKEN_DOMAIN},
    replay::{Cursor, LiveBlock, Replay, Subscribe, SubscribeOptions},
    rpc::{CLOSE_PROTOCOL, CLOSE_RESET, CLOSE_UNAUTHENTICATED},
    Ingress, Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::DeviceScope;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{
    sync::{Arc, Barrier},
    time::Duration,
};
use tempfile::TempDir;
use tokio_tungstenite::{
    tungstenite::{self, client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
use tower::ServiceExt;

const COOKIE_NAME: &str = "harness_session_8787";

struct Fixture {
    server: Server,
    token: String,
    admin: Device,
    _dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::new(dir.path().join("data"));
        config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
        let store = Store::open(config).unwrap();
        let token = auth::load_or_create_key(&dir.path().join("auth")).unwrap();
        let server = Server::new(
            store,
            Allowlist::new(
                vec!["127.0.0.1:8787".into(), "tunnel.example:443".into()],
                vec!["http://127.0.0.1:8787".into(), "https://tunnel.example:443".into()],
            )
            .unwrap(),
        )
        .unwrap();
        server.auth.bootstrap(&token, 1000).unwrap();
        let admin = server.auth.by_token(&token, 1000).unwrap();
        Self { server, token, admin, _dir: dir }
    }

    fn headers(&self, origin: Option<&str>, bearer: bool) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("host", "127.0.0.1:8787".parse().unwrap());
        if let Some(o) = origin {
            h.insert("origin", o.parse().unwrap());
        }
        if bearer {
            h.insert("authorization", format!("Bearer {}", self.token).parse().unwrap());
        }
        h
    }

    fn code(&self, scopes: Vec<DeviceScope>, ttl: i64, at: i64) -> (String, i64) {
        self.server.auth.create_pair(&self.admin, scopes, ttl, at, None).unwrap()
    }

    fn child(&self, scopes: Vec<DeviceScope>) -> (Device, String) {
        let (code, _) = self.code(scopes, 300, 1000);
        let (_, token) = self.server.auth.consume(&code, "child", "native", PairSource::Lan, 1000).unwrap();
        (self.server.auth.by_token(&token, 1000).unwrap(), token)
    }

    fn append(&self, stream: &str, kind: &str, data: Value) -> u64 {
        append(&self.server.auth.store, stream, kind, data)
    }

    fn request(&self, mode: &str, cursor: Option<Cursor>) -> Subscribe {
        Subscribe { session_ids: vec!["s-a".into()], include_global: true, mode: mode.into(), cursor }
    }

    fn begin(&self, device: &Device, request: Subscribe) -> harness_server::Result<Replay> {
        self.server.dispatcher.begin(device, request, SubscribeOptions::default())
    }

    fn cursor(&self, key: &str, gseq: u64) -> Cursor {
        Cursor {
            subscription_key: key.into(),
            log_epoch: self.server.dispatcher.log_epoch.clone(),
            gseq: gseq.to_string(),
        }
    }

    async fn http(
        &self,
        method: &str,
        path: &str,
        origin: Option<&str>,
        cookie: Option<&str>,
        csrf: Option<&str>,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:8787")
            .header("content-type", "application/json");
        if let Some(o) = origin {
            req = req.header("origin", o);
        } else if method == "GET" && path == "/auth/session" {
            req = req.header("sec-fetch-site", "same-origin");
        }
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        if let Some(c) = csrf {
            req = req.header("x-harness-csrf", c);
        }
        let res = self.server.clone().router().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, value)
    }
}

fn append(store: &Store, stream: &str, kind: &str, data: Value) -> u64 {
    let stream = stream.to_owned();
    let kind = kind.to_owned();
    let id = auth::random_secret().unwrap();
    store.write_with(move |tx,_| {
        tx.execute("INSERT OR IGNORE INTO stream(id,kind) VALUES (?1,?2)",(&stream,if stream=="global" {"global"}else{"session"}))?;
        tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1",[&stream])?;
        let seq:i64=tx.query_row("SELECT last_seq FROM stream WHERE id=?1",[&stream],|r|r.get(0))?;
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,?2,?3,?4,1,1000,?5)",(id,stream,seq,kind,data.to_string()))?;Ok(tx.last_insert_rowid() as u64)
    }).unwrap()
}

fn live(f: &Fixture, rev: &str, text: &str) {
    f.server
        .dispatcher
        .set_live(LiveBlock {
            reasoning: String::new(),
            session_id: "s-a".into(),
            message_id: "m-a".into(),
            rev: rev.into(),
            text: text.into(),
            thinking_tokens: None,
            updated_at_ms: None,
        })
        .unwrap();
}

fn event_gseq(messages: &[Value]) -> Vec<u64> {
    messages
        .iter()
        .filter(|m| m["method"] == "event")
        .map(|m| m["params"]["gseq"].as_str().unwrap().parse().unwrap())
        .collect()
}

fn err_code<T>(r: harness_server::Result<T>) -> i32 {
    match r {
        Ok(_) => panic!("expected deterministic rejection"),
        Err(e) => e.code,
    }
}

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct Running {
    url: String,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    async fn start(f: &Fixture) -> Self {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, rx) = tokio::sync::oneshot::channel();
        let router = f.server.clone().router();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });
        Self { url: format!("ws://127.0.0.1:{port}/rpc"), stop, task }
    }

    async fn connect(
        &self,
        token: Option<&str>,
        origin: Option<&str>,
        protocol: bool,
    ) -> Result<Ws, tungstenite::Error> {
        let mut r = self.url.clone().into_client_request().unwrap();
        r.headers_mut().insert("host", "127.0.0.1:8787".parse().unwrap());
        if let Some(t) = token {
            r.headers_mut().insert("authorization", format!("Bearer {t}").parse().unwrap());
        }
        if let Some(o) = origin {
            r.headers_mut().insert("origin", o.parse().unwrap());
        }
        if protocol {
            r.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
        }
        tokio_tungstenite::connect_async(r).await.map(|(s, _)| s)
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(30), self.task).await.unwrap().unwrap();
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }
}

async fn recv(ws: &mut Ws) -> Value {
    let m = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
    serde_json::from_str(m.to_text().unwrap()).unwrap()
}

async fn call(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    ws.send(Message::text(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())).await.unwrap();
    recv(ws).await
}

async fn initialize(ws: &mut Ws) -> Value {
    call(ws,"init","initialize",json!({"client":{"name":"test","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":[],"client_instance_id":"test"})).await
}

async fn replay_features(ws: &mut Ws, features: &[&str]) {
    let initialized = call(
        ws,
        "init",
        "initialize",
        json!({
            "client":{"name":"test","version":"1"}, "protocol":{"major":1,"min_minor":0,"max_minor":0},
            "features":features, "client_instance_id":"test"
        }),
    )
    .await;
    for feature in features {
        assert_eq!(initialized["result"]["capabilities"][*feature], true);
    }
}

async fn baseline_until_synced(ws: &mut Ws) -> (Vec<Value>, Option<String>, usize) {
    let mut events = Vec::new();
    let mut earlier = None;
    let mut bytes = 0;
    loop {
        let wire = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
        let text = wire.to_text().unwrap();
        bytes += text.len();
        let frame: Value = serde_json::from_str(text).unwrap();
        match frame["method"].as_str() {
            Some("subscription.synced") => return (events, earlier, bytes),
            Some("subscription.snapshot") => {
                earlier = frame["params"]["history_before_seq"].as_str().map(str::to_owned);
                events.extend(frame["params"]["timeline"].as_array().unwrap().iter().cloned());
            }
            _ => panic!("unexpected replay frame: {frame}"),
        }
    }
}

async fn closed_code(ws: &mut Ws) -> u16 {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
        if let Message::Close(Some(c)) = m {
            return u16::from(c.code);
        }
    }
}

// 大夹具只占一次写事务，避免测试被 fsync 主导 / Bulk fixtures use one writer transaction rather than fsync per event.
fn history(f: &Fixture, stream: &str, count: usize, bytes: usize) {
    let stream = stream.to_owned();
    let text = "x".repeat(bytes);
    let prefix = auth::random_secret().unwrap();
    f.server.auth.store.write_with(move |tx,_| {
        tx.execute("INSERT OR IGNORE INTO stream(id,kind) VALUES (?1,'session')",[&stream])?;
        let start:i64=tx.query_row("SELECT last_seq FROM stream WHERE id=?1",[&stream],|r|r.get(0))?;
        let mut q=tx.prepare("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,?2,?3,'message.checkpoint',1,1000,?4)")?;
        for i in 0..count {q.execute((format!("{prefix}-{i}"),&stream,start+i as i64+1,json!({"text":text,"index":i}).to_string()))?;}
        tx.execute("UPDATE stream SET last_seq=?2 WHERE id=?1",(&stream,start+count as i64))?;Ok(())
    }).unwrap();
}

fn bounded_batch(sub: &harness_server::replay::Subscription, messages: &[Value]) {
    use harness_server::replay::{BATCH_BYTES, PAGE_BYTES};
    let bytes: usize = messages.iter().map(|m| m.to_string().len()).sum();
    assert!(bytes <= BATCH_BYTES);
    assert!(sub.metrics.peak_page_bytes <= PAGE_BYTES);
    assert!(sub.metrics.peak_batch_bytes <= BATCH_BYTES);
}
