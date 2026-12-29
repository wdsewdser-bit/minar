//! Native RPC transport: same handshake and command envelope as the web client.
use super::{auth, endpoint::RunEndpoint, live_blocks::LiveBlocks, string, Error, ErrorKind, Result};
use futures_util::{SinkExt, StreamExt};
use harness_server::replay::Cursor;
use harness_types::events::LIVE_BLOCK_DELTA_V1;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot, Mutex as AsyncMutex},
    task::JoinHandle,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Pending = Arc<Mutex<Calls>>;

/// Notifications that wait while the client is busy with its own call. A call takes at
/// most 30 s, so a client that has more than this unread is not going to catch up.
const UNREAD_LIMIT: usize = 65_536;

enum Calls {
    Waiting(HashMap<u64, oneshot::Sender<Result<Value>>>),
    /// Nobody reads answers any more, for this reason.
    Closed(&'static str),
}

impl Calls {
    fn take(&mut self, id: u64) -> Option<oneshot::Sender<Result<Value>>> {
        match self {
            Self::Waiting(calls) => calls.remove(&id),
            Self::Closed(_) => None,
        }
    }
}

struct PendingGuard {
    pending: Pending,
    id: u64,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut calls) = self.pending.lock() {
            calls.take(self.id);
        }
    }
}

/// Cloneable request handle sharing the underlying WebSocket sink and response map.
/// Allows concurrent RPC calls (e.g. parallel settings reads, non-blocking TUI hydration).
#[derive(Clone)]
pub struct RpcClient {
    sink: Arc<AsyncMutex<futures_util::stream::SplitSink<Socket, Message>>>,
    pending: Pending,
    next_id: Arc<AtomicU64>,
}

impl RpcClient {
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        match &mut *self.pending.lock().unwrap() {
            Calls::Waiting(calls) => calls.insert(id, tx),
            Calls::Closed(reason) => return Err(Error::transport(*reason)),
        };
        let _guard = PendingGuard { pending: self.pending.clone(), id };
        let frame = Message::Text(
            json!({"jsonrpc":"2.0","id":id.to_string(),"method":method,"params":params}).to_string().into(),
        );
        let answer = async {
            self.sink.lock().await.send(frame).await.map_err(|_| self.closed())?;
            rx.await.map_err(|_| self.closed())?
        };
        tokio::time::timeout(Duration::from_secs(30), answer)
            .await
            .map_err(|_| Error::transport("RPC timed out; command outcome may be unknown"))?
    }

    fn closed(&self) -> Error {
        Error::transport(match &*self.pending.lock().unwrap() {
            Calls::Closed(reason) => reason,
            Calls::Waiting(_) => "RPC connection closed",
        })
    }
}

pub(super) fn parse_rpc_error(error: &Value) -> Error {
    let code = error["code"].as_i64().unwrap_or(0);
    let message = error["message"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let code_name = error["data"]["code_name"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let detail = match (code_name, message) {
        (Some(name), Some(msg)) if name != msg => format!("RPC error {name}: {msg} (code {code})"),
        (Some(name), _) => format!("RPC error {name} (code {code})"),
        (None, Some(msg)) => format!("RPC error {msg} (code {code})"),
        (None, None) => {
            format!("RPC rejected (code {code}); check permissions, session and configuration")
        }
    };
    Error { kind: ErrorKind::Rpc(code), ..Error::client(detail) }
}

pub struct Rpc {
    url: String,
    token: String,
    client: RpcClient,
    pub events: mpsc::Receiver<Value>,
    reader: JoinHandle<()>,
    pub log_epoch: String,
}
impl Drop for Rpc {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
impl Rpc {
    /// The address and the credential, for a connection that replaces this one.
    pub(super) fn address(&self) -> (String, String) {
        (self.url.clone(), self.token.clone())
    }
    pub(super) fn endpoint(&self) -> RunEndpoint<'_> {
        RunEndpoint { url: &self.url, token: &self.token }
    }
    pub async fn connect(url: &str, token: &str) -> Result<Self> {
        let ws = format!("{}/rpc", auth::transport_url(url).replacen("http", "ws", 1));
        let mut request = ws.into_client_request().map_err(|_| Error::client("Invalid WebSocket URL"))?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {token}").parse().map_err(|_| Error::client("Invalid saved credential"))?,
        );
        request.headers_mut().insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
        let (socket, response) = tokio::time::timeout(Duration::from_secs(15), connect_async(request))
            .await
            .map_err(|_| Error::transport("Connection timed out"))?
            .map_err(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(response)
                    if matches!(response.status().as_u16(), 401 | 403) =>
                {
                    Error::client("LOCAL_AUTH_REQUIRED")
                }
                _ => Error::transport(format!(
                    "Cannot connect to {url}. Check the address and that the server runs: harness serve"
                )),
            })?;
        if response.headers().get("Sec-WebSocket-Protocol").and_then(|h| h.to_str().ok()) != Some("harness.rpc.v1") {
            return Err(Error::client("Server did not negotiate harness.rpc.v1"));
        }
        let (sink, mut stream) = socket.split();
        let pending = Arc::new(Mutex::new(Calls::Waiting(HashMap::new())));
        let reader_pending = pending.clone();
        let (tx, events) = mpsc::channel(UNREAD_LIMIT);
        let reader = tokio::spawn(async move {
            let mut reason = "RPC connection closed";
            while let Some(Ok(frame)) = stream.next().await {
                match frame {
                    Message::Text(text) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            break;
                        };
                        if let Some(id) = value["id"].as_str().and_then(|id| id.parse::<u64>().ok()) {
                            if let Some(reply) = reader_pending.lock().unwrap().take(id) {
                                let result = if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
                                    Err(parse_rpc_error(error))
                                } else {
                                    Ok(value["result"].clone())
                                };
                                let _ = reply.send(result);
                            }
                        } else if tx.try_send(value).is_err() {
                            reason = "RPC connection closed: this client fell too far behind the events";
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            // Channel closure is an explicit failure, never a successful truncated run.
            *reader_pending.lock().unwrap() = Calls::Closed(reason);
        });
        let client = RpcClient { sink: Arc::new(AsyncMutex::new(sink)), pending, next_id: Arc::new(AtomicU64::new(0)) };
        let mut rpc =
            Self { url: url.to_owned(), token: token.to_owned(), client, events, reader, log_epoch: String::new() };
        let initialized = rpc.call("initialize", json!({"client":{"name":"CLI","version":env!("CARGO_PKG_VERSION")},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":["ephemeral_blocks_v1",LIVE_BLOCK_DELTA_V1],"client_instance_id":harness_server::auth::random_secret().map_err(|_| Error::client("Random generation failed"))?})).await?;
        rpc.log_epoch = string(&initialized, "log_epoch");
        Ok(rpc)
    }
    pub fn client(&self) -> RpcClient {
        self.client.clone()
    }
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.client.call(method, params).await
    }
    pub async fn mutate(&self, method: &str, mut params: Value) -> Result<Value> {
        Self::add_command(&mut params)?;
        self.call(method, params).await
    }
    pub fn add_command(params: &mut Value) -> Result<()> {
        params["command"] = json!({"id":harness_server::auth::random_secret().map_err(|_| Error::client("Random generation failed"))?,"created_at_ms":harness_server::auth::now_ms()});
        Ok(())
    }
    pub async fn start_subscription(&self, session: &str, cursor: Option<&Cursor>) -> Result<Value> {
        self.call(
            "event.subscribe",
            json!({"session_ids":[session],"include_global":false,"mode":if cursor.is_some() { "resume" } else { "baseline" },"cursor":cursor}),
        )
        .await
    }
    pub(super) async fn subscribe(&mut self, session: &str) -> Result<(Cursor, LiveBlocks)> {
        self.start_subscription(session, None).await?;
        let mut live_blocks = LiveBlocks::default();
        // Drain the baseline before submitting input. Historical turns must not end a new run.
        loop {
            let event = tokio::time::timeout(Duration::from_secs(30), self.events.recv())
                .await
                .map_err(|_| Error::client("Subscription timed out"))?
                .ok_or_else(|| Error::client("Subscription connection closed"))?;
            if event["method"] == "subscription.snapshot" {
                for block in event["params"]["live_blocks"].as_array().into_iter().flatten() {
                    live_blocks.snapshot(block);
                }
            } else if event["method"] == "subscription.synced" {
                let cursor = serde_json::from_value(event["params"].clone())
                    .map_err(|_| Error::client("Invalid subscription cursor"))?;
                return Ok((cursor, live_blocks));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    #[test]
    fn parse_rpc_error_surfaces_code_name_and_message() {
        let same = parse_rpc_error(&json!({
            "code": -32006,
            "message": "SESSION_BUSY",
            "data": {"code_name": "SESSION_BUSY"}
        }));
        assert_eq!(same.kind, ErrorKind::Rpc(-32006));
        assert_eq!(same.message, "RPC error SESSION_BUSY (code -32006)");

        let distinct = parse_rpc_error(&json!({
            "code": -32005,
            "message": "Expected seq 4 but stream is at 5",
            "data": {"code_name": "REVISION_CONFLICT"}
        }));
        assert_eq!(distinct.kind, ErrorKind::Rpc(-32005));
        assert!(distinct.message.contains("REVISION_CONFLICT"), "{}", distinct.message);
        assert!(distinct.message.contains("Expected seq 4 but stream is at 5"), "{}", distinct.message);
        assert!(distinct.message.contains("-32005"), "{}", distinct.message);

        let message_only = parse_rpc_error(&json!({
            "code": -32000,
            "message": "permission denied for workspace"
        }));
        assert_eq!(message_only.kind, ErrorKind::Rpc(-32000));
        assert!(message_only.message.contains("permission denied for workspace"), "{}", message_only.message);

        let fallback = parse_rpc_error(&json!({"code": -32099}));
        assert_eq!(fallback.kind, ErrorKind::Rpc(-32099));
        assert!(fallback.message.contains("-32099"), "{}", fallback.message);
    }

    #[tokio::test]
    async fn live_rpc_surfaces_server_error_message_and_code_name() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(stream, |_req: &Request, mut resp: Response| {
                resp.headers_mut().insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
                Ok(resp)
            })
            .await
            .unwrap();
            let (mut sink, mut rx) = ws.split();
            while let Some(Ok(Message::Text(raw))) = rx.next().await {
                let req: Value = serde_json::from_str(&raw).unwrap();
                let id = req["id"].clone();
                let reply = match req["method"].as_str().unwrap_or("") {
                    "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocol_version":1,"log_epoch":"ep1"}}),
                    "session.update" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32005,
                            "message": "Stale revision",
                            "data": {"code_name": "REVISION_CONFLICT"}
                        }
                    }),
                    _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
                };
                sink.send(Message::Text(reply.to_string().into())).await.unwrap();
            }
        });

        let rpc = Rpc::connect(&format!("http://{addr}"), "tok").await.unwrap();
        let err = rpc.call("session.update", json!({})).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Rpc(-32005));
        assert!(err.message.contains("REVISION_CONFLICT"), "{}", err.message);
        assert!(err.message.contains("Stale revision"), "{}", err.message);
        drop(rpc);
        server.abort();
    }
}
