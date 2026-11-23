//! JSON-RPC 验证、设备管理和传输屏障 / JSON-RPC validation, device management and transport barriers.
use crate::{
    auth::{self, Device},
    replay::{Subscribe, Subscription},
    Error, Result, Server,
};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::HeaderMap,
    response::Response,
};
use harness_types::rpc::{MAX_WS_FRAME_BYTES, RPC_SUBPROTOCOL};
use harness_types::{events::LIVE_BLOCK_DELTA_V1, InitializeParams};
use serde_json::{json, Value};
use std::time::Duration;

macro_rules! handler {
    (|$server:pat_param, $device:pat_param, $method:pat_param, $params:pat_param| $body:expr) => {
        |$server, $device, $method, $params| Box::pin(async move { $body })
    };
}

mod catalog;
mod decision;
mod devices;
mod keepalive;
mod mcp;
mod metering;
mod registry;
mod replay;
mod sessions;
mod settings;
mod transport;
mod turns;
mod unwired;

pub(crate) use registry::dispatch;

// SPEC 没有分配关闭码，采用保守的应用码 / SPEC assigns no close codes; use conservative application codes.
pub const CLOSE_UNAUTHENTICATED: u16 = 4401;
pub const CLOSE_PROTOCOL: u16 = 4400;
pub const CLOSE_RESET: u16 = 4411;
pub struct RpcService {
    device_commands: devices::CommandCache,
    pub instance_id: String,
}
impl Default for RpcService {
    fn default() -> Self {
        Self::new()
    }
}
impl RpcService {
    pub fn new() -> Self {
        Self {
            device_commands: Default::default(),
            instance_id: auth::random_secret().expect("OS entropy unavailable"),
        }
    }
}
pub async fn upgrade(
    State(server): State<Server>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response> {
    let origin = server.allowlist.check(&headers)?;
    let device = server
        .auth
        .authenticate(&headers, origin.as_deref(), auth::now_ms())?;
    let protocols = auth::single(&headers, "sec-websocket-protocol")?.ok_or_else(Error::invalid)?;
    if !protocols.split(',').any(|s| s.trim() == RPC_SUBPROTOCOL) {
        return Err(Error::invalid());
    }
    Ok(ws
        .protocols([RPC_SUBPROTOCOL])
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .max_message_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| run(socket, server, device)))
}
fn response(id: Value, result: Result<Value>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(e) => {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":e.code,"message":e.message,"data":{"code_name":e.message}}})
        }
    }
}
// A short frame deadline mistakes sustained backpressure for a dead connection.
// Bound each send (axum does not expose partial write progress), while keeping a
// terminal Close best-effort and letting revocation interrupt an ordinary send.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug)]
enum CloseReason {
    SendTimeout,
    SendError,
    InitTimeout,
    SubscriptionPollError { error: Error, through: u64 },
    Unauthenticated,
    Protocol,
}
impl CloseReason {
    fn wire_code(&self) -> u16 {
        match self {
            Self::Unauthenticated => CLOSE_UNAUTHENTICATED,
            Self::InitTimeout | Self::Protocol => CLOSE_PROTOCOL,
            _ => CLOSE_RESET,
        }
    }
    fn label(&self) -> &'static str {
        match self {
            Self::SendTimeout => "send timeout",
            Self::SendError => "send error",
            Self::InitTimeout => "init timeout",
            Self::SubscriptionPollError { .. } => "subscription poll error",
            Self::Unauthenticated => "unauthenticated",
            Self::Protocol => "protocol",
        }
    }
}

struct Connection<'a> {
    socket: WebSocket,
    device: &'a Device,
    revoked: tokio::sync::watch::Receiver<bool>,
    // Successfully flushed payload bytes; excludes framing and partial failed sends.
    sent_bytes: u64,
}
impl Connection<'_> {
    fn is_revoked(&self) -> bool {
        *self.revoked.borrow()
            || self
                .device
                .expires_at_ms
                .is_some_and(|e| auth::now_ms() >= e)
    }

    async fn send(&mut self, value: Value) -> std::result::Result<(), CloseReason> {
        let text = value.to_string();
        if text.len() > MAX_WS_FRAME_BYTES {
            return Err(CloseReason::Protocol);
        }
        self.send_frame(Message::Text(text.into())).await
    }

    async fn send_frame(&mut self, message: Message) -> std::result::Result<(), CloseReason> {
        if self.is_revoked() {
            return Err(CloseReason::Unauthenticated);
        }
        let bytes = match &message {
            Message::Text(text) => text.len(),
            Message::Binary(data) | Message::Ping(data) | Message::Pong(data) => data.len(),
            Message::Close(_) => 0,
        } as u64;
        let expires = self.device.expires_at_ms;
        let delay = expires
            .map(|e| Duration::from_millis(e.saturating_sub(auth::now_ms()).max(0) as u64))
            .unwrap_or_default();
        tokio::select! {biased;
            _ = self.revoked.changed() => Err(CloseReason::Unauthenticated),
            _ = tokio::time::sleep(delay), if expires.is_some() => Err(CloseReason::Unauthenticated),
            result = tokio::time::timeout(SEND_TIMEOUT, self.socket.send(message)) => match result {
                Ok(Ok(())) => { self.sent_bytes += bytes; Ok(()) }
                Ok(Err(_)) => Err(CloseReason::SendError),
                Err(_) => Err(CloseReason::SendTimeout),
            }
        }
    }

    async fn close(&mut self, reason: CloseReason) {
        if let CloseReason::SubscriptionPollError { error, through } = &reason {
            eprintln!(
                "WebSocket subscription poll failed: device_id={:?} through={through} code={} error={}",
                self.device.id, error.code, error.message,
            );
        }
        let reason = if self.is_revoked() {
            CloseReason::Unauthenticated
        } else {
            reason
        };
        eprintln!(
            "WebSocket close: reason={} device_id={:?} sent_bytes={}",
            reason.label(),
            self.device.id,
            self.sent_bytes
        );
        let _ = tokio::time::timeout(
            CLOSE_TIMEOUT,
            self.socket.send(Message::Close(Some(CloseFrame {
                code: reason.wire_code(),
                reason: "connection closed".into(),
            }))),
        )
        .await;
    }
}
fn parse(text: &str) -> Result<(String, String, Value)> {
    let v: Value = serde_json::from_str(text).map_err(|_| Error::rpc(-32700, "PARSE_ERROR"))?;
    if !v.is_object() || v.get("jsonrpc") != Some(&json!("2.0")) {
        return Err(Error::rpc(-32600, "INVALID_REQUEST"));
    }
    let id = v
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(|| Error::rpc(-32600, "INVALID_REQUEST"))?;
    let method = v
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::rpc(-32600, "INVALID_REQUEST"))?;
    let params = v.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Err(Error::invalid());
    }
    Ok((id.to_owned(), method.to_owned(), params))
}
async fn run(socket: WebSocket, server: Server, device: Device) {
    let mut conn = Connection {
        socket,
        device: &device,
        revoked: server.auth.watch(&device),
        sent_bytes: 0,
    };
    if let Err(reason) = serve(&mut conn, &server).await {
        conn.close(reason).await;
    }
}

async fn serve(conn: &mut Connection<'_>, server: &Server) -> std::result::Result<(), CloseReason> {
    let device = conn.device;
    if server.auth.current(device, auth::now_ms()).is_err() || conn.is_revoked() {
        return Err(CloseReason::Unauthenticated);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut initialized = false;
    let mut live_deltas = false;
    let mut subscription: Option<Subscription> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {biased;
            _ = conn.revoked.changed() => return Err(CloseReason::Unauthenticated),
            _ = tokio::time::sleep_until(deadline), if !initialized => return Err(CloseReason::InitTimeout),
            _ = tick.tick() => {
                if server.auth.current(device, auth::now_ms()).is_err() {
                    return Err(CloseReason::Unauthenticated);
                }
                if let Some(sub) = subscription.as_mut() {
                    let messages = server.dispatcher.poll(sub).map_err(|error| CloseReason::SubscriptionPollError { error, through: sub.through })?;
                    for message in messages {
                        conn.send(message).await?;
                    }
                }
            },
            message = conn.socket.recv() => {
                let text = match message {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Ping(t))) => {
                        conn.send_frame(Message::Pong(t)).await?;
                        continue;
                    }
                    Some(Ok(Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Ok(()),
                    _ => return Err(CloseReason::Protocol),
                };
                let (id, method, params) = match parse(&text) {
                    Ok(r) => r,
                    Err(e) => {
                        conn.send(response(Value::Null, Err(e))).await?;
                        continue;
                    }
                };
                if server.auth.current(device, auth::now_ms()).is_err() {
                    return Err(CloseReason::Unauthenticated);
                }
                let result=if !initialized {
                    if method!="initialize" {Err(Error::rpc(-32600,"INVALID_REQUEST"))}else if params.as_object().is_some_and(|p|p.keys().any(|k|!matches!(k.as_str(),"client"|"protocol"|"features"|"client_instance_id"))) {Err(Error::invalid())}else{
                        match serde_json::from_value::<InitializeParams>(params.clone()) {
                            Ok(p) if p.protocol.major==1 && p.protocol.min_minor==0 && p.protocol.max_minor>=p.protocol.min_minor=>{
                                initialized=true;
                                live_deltas = p.features.iter().any(|f| f == LIVE_BLOCK_DELTA_V1);
                                let methods = registry::advertised_methods(server.runtime.is_some());
                                Ok(json!({"server_instance_id":server.rpc.instance_id,"protocol":{"major":1,"minor":0},"device":{"id":device.id,"scopes":device.scopes},"limits":{"max_frame_bytes":MAX_WS_FRAME_BYTES},"capabilities":{"methods":methods,"ephemeral_blocks_v1":true,"live_block_delta_v1":true},"log_epoch":server.dispatcher.log_epoch}))
                            },Ok(_)=>Err(Error::rpc(-32003,"VERSION_UNSUPPORTED")),Err(_)=>Err(Error::invalid())
                        }
                    }
                } else if method == "initialize" { Err(Error::rpc(-32600, "INVALID_REQUEST")) }
                else if method == "event.subscribe" {
                    // Subscribing to a timeline opens the session: warm the decision pool.
                    if let Some(rt) = &server.runtime {
                        if params.get("session_ids").and_then(Value::as_array).is_some_and(|ids|ids.iter().filter_map(Value::as_str).any(|id|id!="global")) {
                            rt.registry.decision.warm();
                        }
                    }
                    let replay = serde_json::from_value::<Subscribe>(params).map_err(Error::from)
                        .and_then(|request| server.dispatcher.begin_with_live_deltas(device, request, live_deltas));
                    match replay {
                        Ok(replay) => {
                            conn.send(response(json!(id), Ok(replay.acceptance))).await?;
                            for message in replay.notifications {
                                conn.send(message).await?;
                            }
                            let mut sub = replay.subscription;
                            while sub.replay_pending() {
                                // Fetch the next page only after sending this bounded batch.
                                let messages = server.dispatcher.poll(&mut sub).map_err(|error| CloseReason::SubscriptionPollError { error, through: sub.through })?;
                                for message in messages {
                                    conn.send(message).await?;
                                }
                            }
                            subscription = Some(sub);
                            continue;
                        }
                        Err(e) => Err(e),
                    }
                } else { dispatch(server, device, &method, params).await };
                conn.send(response(json!(id), result)).await?;
            }
        }
    }
}
