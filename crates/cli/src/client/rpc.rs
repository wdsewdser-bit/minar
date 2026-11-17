//! Native RPC transport: same handshake and command envelope as the web client.
use super::{Error, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;
pub struct Rpc {
    sink: futures_util::stream::SplitSink<Socket, Message>,
    pending: Pending,
    pub events: mpsc::Receiver<Value>,
    reader: JoinHandle<()>,
    next_id: u64,
}
impl Drop for Rpc {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
impl Rpc {
    pub async fn connect(url: &str, token: &str) -> Result<Self> {
        let ws = format!(
            "{}/rpc",
            super::auth::transport_url(url).replacen("http", "ws", 1)
        );
        let mut request = ws
            .into_client_request()
            .map_err(|_| Error::client("Invalid WebSocket URL"))?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {token}")
                .parse()
                .map_err(|_| Error::client("Invalid saved credential"))?,
        );
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
        let (socket, response) =
            tokio::time::timeout(Duration::from_secs(15), connect_async(request))
                .await
                .map_err(|_| Error::client("Connection timed out"))?
                .map_err(|error| match error {
                    tokio_tungstenite::tungstenite::Error::Http(response)
                        if matches!(response.status().as_u16(), 401 | 403) =>
                    {
                        Error::client("LOCAL_AUTH_REQUIRED")
                    }
                    _ => Error::client(
                        "Cannot connect/authenticate; check serve, URL and saved token",
                    ),
                })?;
        if response
            .headers()
            .get("Sec-WebSocket-Protocol")
            .and_then(|h| h.to_str().ok())
            != Some("harness.rpc.v1")
        {
            return Err(Error::client("Server did not negotiate harness.rpc.v1"));
        }
        let (sink, mut stream) = socket.split();
        let pending: Pending = Arc::default();
        let reader_pending = pending.clone();
        let (tx, events) = mpsc::channel(1024);
        let reader = tokio::spawn(async move {
            while let Some(Ok(frame)) = stream.next().await {
                match frame {
                    Message::Text(text) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            break;
                        };
                        if let Some(id) = value["id"].as_str().and_then(|id| id.parse::<u64>().ok())
                        {
                            if let Some(reply) = reader_pending.lock().unwrap().remove(&id) {
                                let result = if value.get("error").is_some() {
                                    let code = value["error"]["code"].as_i64().unwrap_or(0);
                                    Err(Error::client(format!("RPC rejected (code {code}); check permissions, session and configuration")))
                                } else {
                                    Ok(value["result"].clone())
                                };
                                let _ = reply.send(result);
                            }
                        } else if tx.try_send(value).is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            // Channel closure is an explicit failure, never a successful truncated run.
            reader_pending.lock().unwrap().clear();
        });
        let mut rpc = Self {
            sink,
            pending,
            events,
            reader,
            next_id: 0,
        };
        rpc.call("initialize", json!({"client":{"name":"CLI","version":env!("CARGO_PKG_VERSION")},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":["ephemeral_blocks_v1"],"client_instance_id":harness_server::auth::random_secret().map_err(|_| Error::client("Random generation failed"))?})).await?;
        Ok(rpc)
    }
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let result = async {
            self.sink
                .send(Message::Text(
                    json!({"jsonrpc":"2.0","id":id.to_string(),"method":method,"params":params})
                        .to_string()
                        .into(),
                ))
                .await
                .map_err(|_| Error::client("RPC connection closed"))?;
            tokio::time::timeout(Duration::from_secs(30), rx)
                .await
                .map_err(|_| {
                    Error::client("RPC timed out; command outcome may be unknown; not retried")
                })?
                .map_err(|_| Error::client("RPC connection closed"))?
        }
        .await;
        self.pending.lock().unwrap().remove(&id);
        result
    }
    pub async fn mutate(&mut self, method: &str, mut params: Value) -> Result<Value> {
        params["command"] = json!({"id":harness_server::auth::random_secret().map_err(|_| Error::client("Random generation failed"))?,"created_at_ms":harness_server::auth::now_ms()});
        self.call(method, params).await
    }
    pub async fn subscribe(&mut self, session: &str) -> Result<()> {
        self.call(
            "event.subscribe",
            json!({"session_ids":[session],"include_global":false,"mode":"baseline"}),
        )
        .await?;
        // Drain the baseline before submitting input. Historical turns must not end a new run.
        loop {
            let event = tokio::time::timeout(Duration::from_secs(30), self.events.recv())
                .await
                .map_err(|_| Error::client("Subscription timed out"))?
                .ok_or_else(|| Error::client("Subscription connection closed"))?;
            if event["method"] == "subscription.synced" {
                return Ok(());
            }
        }
    }
}
