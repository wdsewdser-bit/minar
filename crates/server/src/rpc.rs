//! JSON-RPC 验证、设备管理和传输屏障 / JSON-RPC validation, device management and transport barriers.
use crate::{
    auth::{self, Device},
    replay::{Subscribe, Subscription},
    Error, Ingress, Result, Server,
};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::HeaderMap,
    response::Response,
    Extension, Json,
};
use futures_util::{
    future::BoxFuture,
    stream::{FuturesUnordered, SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use harness_types::rpc::{MAX_WS_FRAME_BYTES, RPC_SUBPROTOCOL};
use harness_types::{events::LIVE_BLOCK_DELTA_V1, InitializeParams};
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

macro_rules! handler {
    (|$server:pat_param, $device:pat_param, $method:pat_param, $params:pat_param| $body:expr) => {
        crate::rpc::registry::Handler::Blocking(|$server, $device, $method, $params| $body)
    };
    (async |$server:pat_param, $device:pat_param, $method:pat_param, $params:pat_param| $body:expr) => {
        crate::rpc::registry::Handler::Async(|$server, $device, $method, $params| Box::pin(async move { $body }))
    };
}

mod automation;
mod catalog;
mod decision;
mod devices;
pub(crate) mod history;
mod keepalive;
mod mcp;
mod metering;
mod registry;
mod replay;
mod sessions;
mod settings;
mod system;
mod transport;
mod turns;
mod unwired;
mod workbench;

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
    Extension(ingress): Extension<Ingress>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response> {
    let origin = server.allowlist.check(&headers)?;
    let auth = server.auth.clone();
    let auth_headers = headers.clone();
    let device =
        crate::blocking(move || auth.authenticate(&auth_headers, origin.as_deref(), ingress, auth::now_ms())).await?;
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
/// Stop is usable even while the browser's timeline WebSocket is reconnecting.
/// Keep this endpoint cookie-only and subject to the same Send scope and dedupe.
pub(crate) async fn interrupt_http(
    State(server): State<Server>,
    Extension(ingress): Extension<Ingress>,
    headers: HeaderMap,
    Json(params): Json<Value>,
) -> Result<Json<Value>> {
    let origin = server.allowlist.check(&headers)?;
    if origin.is_none() || headers.contains_key(axum::http::header::AUTHORIZATION) {
        return Err(Error::forbidden());
    }
    let auth = server.auth.clone();
    let device = crate::blocking(move || {
        let device = auth.cookie_session(&headers, ingress, auth::now_ms())?;
        if !auth::constant_time_eq_opt(auth::single(&headers, "x-harness-csrf")?, &auth.csrf(&device)) {
            return Err(Error::forbidden());
        }
        Ok(device)
    })
    .await?;
    Ok(Json(dispatch(&server, &device, "turn.interrupt", params).await?))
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
const SLOW_REQUEST_THRESHOLD: Duration = Duration::from_millis(500);
// 在途（含等许可的）只读请求上限；到顶后暂不取后续请求 / In-flight reads (queued for a slot included); later requests wait once it is reached.
const PARALLEL_READ_CAP: usize = 16;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
pub(crate) const BASELINE_GZIP_V1: &str = "baseline_gzip_v1";
const GZIP_THRESHOLD_BYTES: usize = 2048;

#[derive(Debug)]
enum CloseReason {
    SendTimeout,
    SendError,
    InitTimeout,
    SubscriptionPollError {
        error: Error,
        through: u64,
    },
    Unauthenticated,
    /// The device could not be looked up; that says nothing about whether it is still paired.
    AuthLookupFailed,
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
            Self::AuthLookupFailed => "device lookup failed",
            Self::Protocol => "protocol",
        }
    }
}

struct Connection<'a> {
    socket: SplitSink<WebSocket, Message>,
    device: &'a Device,
    revoked: tokio::sync::watch::Receiver<bool>,
    // Successfully flushed payload bytes; excludes framing and partial failed sends.
    sent_bytes: u64,
    gzip: bool,
}
impl Connection<'_> {
    fn is_revoked(&self) -> bool {
        *self.revoked.borrow() || self.device.expires_at_ms.is_some_and(|e| auth::now_ms() >= e)
    }

    async fn send_reply(&mut self, reply: Value) -> std::result::Result<bool, CloseReason> {
        let text = reply.to_string();
        if text.len() > MAX_WS_FRAME_BYTES {
            let error = response(reply["id"].clone(), Err(Error::rpc(-32020, "RESULT_TOO_LARGE")));
            self.send(error).await?;
            return Ok(false);
        }
        self.send_text(text).await?;
        Ok(true)
    }

    async fn send(&mut self, value: Value) -> std::result::Result<(), CloseReason> {
        self.send_text(value.to_string()).await
    }

    async fn send_text(&mut self, text: String) -> std::result::Result<(), CloseReason> {
        if text.len() > MAX_WS_FRAME_BYTES {
            return Err(CloseReason::Protocol);
        }
        if self.gzip && text.len() >= GZIP_THRESHOLD_BYTES {
            // Offload synchronous gzip compression (frames up to 4 MiB) off Tokio async workers.
            let raw_len = text.len();
            let raw_bytes = text.into_bytes();
            let (raw_bytes, compressed) = tokio::task::spawn_blocking(move || {
                let packed = gzip_payload(&raw_bytes);
                (raw_bytes, packed)
            })
            .await
            .map_err(|_| CloseReason::SendError)?;
            if let Some(compressed) = compressed {
                if compressed.len() < raw_len {
                    return self.send_frame(Message::Binary(compressed.into())).await;
                }
            }
            let text = String::from_utf8(raw_bytes).map_err(|_| CloseReason::Protocol)?;
            return self.send_frame(Message::Text(text.into())).await;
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
        let delay =
            expires.map(|e| Duration::from_millis(e.saturating_sub(auth::now_ms()).max(0) as u64)).unwrap_or_default();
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

    async fn close(&mut self, reason: CloseReason, frames_received: u64) {
        if let CloseReason::SubscriptionPollError { error, through } = &reason {
            eprintln!(
                "WebSocket subscription poll failed: device_id={:?} through={through} code={} error={}",
                self.device.id, error.code, error.message,
            );
        }
        let reason = if self.is_revoked() { CloseReason::Unauthenticated } else { reason };
        if matches!(reason, CloseReason::InitTimeout) {
            eprintln!("WebSocket init timeout: device_id={:?} frames_received={frames_received}", self.device.id);
        }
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
fn gzip_payload(input: &[u8]) -> Option<Vec<u8>> {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    let mut encoder = GzEncoder::new(Vec::with_capacity(input.len() / 3), Compression::default());
    encoder.write_all(input).ok()?;
    encoder.finish().ok()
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
    let method = v.get("method").and_then(Value::as_str).ok_or_else(|| Error::rpc(-32600, "INVALID_REQUEST"))?;
    let params = v.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Err(Error::invalid());
    }
    Ok((id.to_owned(), method.to_owned(), params))
}
fn log_slow_request(method: &str, id: &str, device: &Device, received_at: Instant, started_at: Instant) {
    let run = started_at.elapsed();
    let queued = started_at.duration_since(received_at);
    if queued + run >= SLOW_REQUEST_THRESHOLD {
        eprintln!(
            "RPC slow: method={} id={} queued_ms={} run_ms={} device_id={:?}",
            method.escape_debug(),
            id.escape_debug(),
            queued.as_millis(),
            run.as_millis(),
            device.id,
        );
    }
}

// Read scope alone does not rule out connection state or side effects.
// In particular session.get can enqueue a decision warm-up audit write.
fn is_parallel_read(method: &str) -> bool {
    matches!(
        method,
        "session.list"
            | "session.subagents"
            | "usage.get"
            | "usage.receipt"
            | "session.events"
            | "history.search"
            | "ledger.evidence"
            | "ledger.get"
            | "job.list"
            | "job.get"
            | "daemon.list"
            | "automation.list"
            | "system.health"
            | "tool.content"
            | "message.content"
            | "provider.list"
            | "tier.list"
            | "permission.inbox"
    )
}

/// Only a definite "not authenticated" may log the page out: 4401 also stops it from reconnecting.
fn auth_close(error: Error) -> CloseReason {
    if error.code == Error::unauthenticated().code {
        CloseReason::Unauthenticated
    } else {
        CloseReason::AuthLookupFailed
    }
}

async fn check_current(server: &Server, device: &Device) -> std::result::Result<(), CloseReason> {
    let auth = server.auth.clone();
    let device = device.clone();
    crate::blocking(move || auth.current(&device, auth::now_ms())).await.map_err(auth_close)
}

async fn check_initial_auth(
    server: &Server,
    device: &Device,
    deadline: tokio::time::Instant,
) -> std::result::Result<(), CloseReason> {
    tokio::time::timeout_at(deadline, check_current(server, device)).await.map_err(|_| CloseReason::InitTimeout)?
}

async fn dispatch_parallel_read(
    server: Server,
    device: Device,
    id: String,
    method: String,
    params: Value,
    received_at: Instant,
) -> std::result::Result<Value, CloseReason> {
    let Ok(permit) = server.rpc_read_slots.clone().acquire_owned().await else {
        return Ok(response(json!(id), Err(Error::internal())));
    };
    let request_id = id.clone();
    let result = tokio::task::spawn_blocking(move || {
        // The job owns the slot even if the connection drops its JoinHandle.
        let _permit = permit;
        server.auth.current(&device, auth::now_ms()).map_err(auth_close)?;
        let started_at = Instant::now();
        let result = registry::dispatch_blocking(&server, &device, &method, params);
        log_slow_request(&method, &request_id, &device, received_at, started_at);
        Ok(response(json!(request_id), result))
    })
    .await;
    result.unwrap_or_else(|_| Ok(response(json!(id), Err(Error::internal()))))
}

async fn run(socket: WebSocket, server: Server, device: Device) {
    let (sink, source) = socket.split();
    let mut conn =
        Connection { socket: sink, device: &device, revoked: server.auth.watch(&device), sent_bytes: 0, gzip: false };
    let initialized = AtomicBool::new(false);
    let frames_received = AtomicU64::new(0);
    let (incoming, mut requests) = mpsc::channel(64);
    let (outgoing, mut interrupts) = mpsc::channel(8);
    let receive = receive_requests(source, &server, &device, &initialized, &frames_received, incoming, outgoing);
    let result = {
        let serve = serve(&mut conn, &server, &initialized, &mut requests, &mut interrupts);
        tokio::pin!(receive, serve);
        tokio::select! {
            result = &mut serve => result,
            reason = &mut receive => match reason {
                Ok(()) => serve.await,
                Err(reason) => Err(reason),
            },
        }
    };
    if let Err(reason) = result {
        conn.close(reason, frames_received.load(Ordering::Relaxed)).await;
    }
    drop(conn);
    server.auth.prune_disconnected(&device.id);
}

// Read independently of the writer so replay/backpressure cannot delay an
// authorized stop. Requests are admitted in wire order; allowlisted reads
// can finish out of order and interleave with replay pages.
async fn receive_requests(
    mut source: SplitStream<WebSocket>,
    server: &Server,
    device: &Device,
    initialized: &AtomicBool,
    frames_received: &AtomicU64,
    incoming: mpsc::Sender<(Message, Instant)>,
    outgoing: mpsc::Sender<Value>,
) -> std::result::Result<(), CloseReason> {
    let mut stops = FuturesUnordered::new();
    loop {
        tokio::select! {
            Some(reply) = stops.next(), if !stops.is_empty() => {
                if outgoing.send(reply).await.is_err() { return Ok(()); }
            }
            frame = source.next() => {
                let Some(Ok(frame)) = frame else { return Ok(()); };
                match &frame {
                    Message::Close(_) => return Ok(()),
                    // Axum's WebSocket responds to Ping on read. Heartbeats
                    // must not consume the bounded business request queue.
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => {}
                }
                let received_at = Instant::now();
                frames_received.fetch_add(1, Ordering::Relaxed);
                if let Message::Text(text) = &frame {
                    if initialized.load(Ordering::Acquire) {
                        if let Ok((id, method, params)) = parse(text) {
                            if method == "turn.interrupt" && stops.len() < 4 {
                                check_current(server, device).await?;
                                stops.push(async move {
                                    let started_at = Instant::now();
                                    let result = dispatch(server, device, &method, params).await;
                                    log_slow_request(&method, &id, device, received_at, started_at);
                                    response(json!(id), result)
                                });
                                continue;
                            }
                        }
                    }
                }
                // Apply backpressure to the peer, never reset an otherwise
                // healthy socket because the bounded request queue is full.
                if incoming.send((frame, received_at)).await.is_err() { return Ok(()); }
            }
        }
    }
}

async fn serve(
    conn: &mut Connection<'_>,
    server: &Server,
    ready: &AtomicBool,
    requests: &mut mpsc::Receiver<(Message, Instant)>,
    interrupts: &mut mpsc::Receiver<Value>,
) -> std::result::Result<(), CloseReason> {
    let device = conn.device;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    check_initial_auth(server, device, deadline).await?;
    if conn.is_revoked() {
        return Err(CloseReason::Unauthenticated);
    }
    let mut initialized = false;
    let mut live_deltas = false;
    let mut timeline_v1 = false;
    let mut compact_baseline = false;
    let mut baseline_resumable = false;
    let mut subscription: Option<Subscription> = None;
    let mut normal: Option<BoxFuture<'_, Value>> = None;
    let mut reads = FuturesUnordered::new();
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut changes = server.dispatcher.subscribe_changes();
    let mut last_auth_check = tokio::time::Instant::now();
    let mut last_replay = None;
    // 上一页发出过消息且回放未完时立即取下一页；无进展则退回节拍，避免空转。
    // Drain a pending replay without waiting for the tick, but only while pages make progress.
    let mut drain = false;
    loop {
        let (id, method, mut params, received_at) = {
            tokio::select! {
            _ = conn.revoked.changed() => return Err(CloseReason::Unauthenticated),
            _ = tokio::time::sleep_until(deadline), if !initialized => return Err(CloseReason::InitTimeout),
            // 每次只推一页就回到 select!，撤销、中断和普通回复仍能插入。
            // One page per iteration so revocation, interrupts and replies still interleave.
            _ = async {
                if drain {
                    tokio::task::yield_now().await;
                } else if subscription.is_some() {
                    tokio::select! {
                        _ = tick.tick() => {},
                        res = changes.changed() => {
                            if res.is_err() {
                                tick.tick().await;
                            }
                        }
                    }
                } else {
                    tick.tick().await;
                }
            } => {
                let now = auth::now_ms();
                if device.expires_at_ms.is_some_and(|e| e <= now) {
                    return Err(CloseReason::Unauthenticated);
                }
                let refresh = last_auth_check.elapsed() >= Duration::from_secs(2);
                if refresh {
                    check_current(server, device).await?;
                    last_auth_check = tokio::time::Instant::now();
                }
                drain = false;
                if let Some(mut sub) = subscription.take() {
                    if !sub.replay_pending() {
                        // Sample before polling: a concurrent change must wake us again.
                        let version = server.dispatcher.replay_version();
                        if !refresh && last_replay == Some(version) {
                            subscription = Some(sub);
                            continue;
                        }
                        last_replay = Some(version);
                    }
                    let through = sub.through;
                    let dispatcher = server.dispatcher.clone();
                    let (sub, messages) = crate::blocking(move || {
                        let messages = dispatcher.poll(&mut sub)?;
                        Ok((sub, messages))
                    }).await.map_err(|error| CloseReason::SubscriptionPollError { error, through })?;
                    drain = !messages.is_empty() && sub.replay_pending();
                    subscription = Some(sub);
                    for message in messages {
                        conn.send(message).await?;
                    }
                }
                continue;
            },
            Some(reply) = interrupts.recv() => { conn.send_reply(reply).await?; continue; }
            Some(reply) = reads.next(), if !reads.is_empty() => { conn.send_reply(reply?).await?; continue; }
            reply = async { normal.as_mut().expect("pending RPC").await }, if normal.is_some() => {
                normal = None;
                conn.send_reply(reply).await?;
                continue;
            }
            // Do not take the next request while a normal RPC is pending: a parallel read sent after a
            // write on the same connection must observe that write (read-your-writes).
            message = requests.recv(), if normal.is_none() && reads.len() < PARALLEL_READ_CAP => {
                let (text, received_at) = match message {
                    Some((Message::Text(t), received_at)) => (t, received_at),
                    None => return Ok(()),
                    _ => return Err(CloseReason::Protocol),
                };
                let (id, method, params) = match parse(&text) {
                    Ok(r) => r,
                    Err(e) => {
                        conn.send_reply(response(Value::Null, Err(e))).await?;
                        continue;
                    }
                };
                if initialized && is_parallel_read(&method) {
                    reads.push(dispatch_parallel_read(server.clone(), device.clone(), id, method, params, received_at));
                    continue;
                }
                (id, method, params, received_at)
            }
            }
        };
        if !initialized {
            check_initial_auth(server, device, deadline).await?;
        } else {
            check_current(server, device).await?;
        }
        if conn.is_revoked() {
            return Err(CloseReason::Unauthenticated);
        }
        let started_at = Instant::now();
        let result = if !initialized {
            if method != "initialize" {
                Err(Error::rpc(-32600, "INVALID_REQUEST"))
            } else if params.as_object().is_some_and(|p| {
                p.keys().any(|k| !matches!(k.as_str(), "client" | "protocol" | "features" | "client_instance_id"))
            }) {
                Err(Error::invalid())
            } else {
                match serde_json::from_value::<InitializeParams>(params.clone()) {
                    Ok(p)
                        if p.protocol.major == 1
                            && p.protocol.min_minor == 0
                            && p.protocol.max_minor >= p.protocol.min_minor =>
                    {
                        initialized = true;
                        live_deltas = p.features.iter().any(|f| f == LIVE_BLOCK_DELTA_V1);
                        timeline_v1 = p.features.iter().any(|f| f == crate::replay::TIMELINE_WINDOW_V1);
                        compact_baseline = p.features.iter().any(|f| f == crate::replay::BASELINE_COMPACT_V1);
                        baseline_resumable = p.features.iter().any(|f| f == crate::replay::BASELINE_RESUME_V1);
                        let gzip_frames = p.features.iter().any(|f| f == BASELINE_GZIP_V1);
                        let methods = registry::advertised_methods(server.runtime.is_some());
                        conn.gzip = gzip_frames;
                        Ok(
                            json!({"server_instance_id":server.rpc.instance_id,"protocol":{"major":1,"minor":0},"device":{"id":device.id,"scopes":device.scopes},"limits":{"max_frame_bytes":MAX_WS_FRAME_BYTES},"capabilities":{"methods":methods,"ephemeral_blocks_v1":true,"live_block_delta_v1":true,"timeline_window_v1":true,"baseline_resume_v1":true,"baseline_compact_v1":true,"baseline_gzip_v1":true},"log_epoch":server.dispatcher.log_epoch}),
                        )
                    }
                    Ok(_) => Err(Error::rpc(-32003, "VERSION_UNSUPPORTED")),
                    Err(_) => Err(Error::invalid()),
                }
            }
        } else if method == "initialize" {
            Err(Error::rpc(-32600, "INVALID_REQUEST"))
        } else if method == "event.subscribe" {
            // Subscribing to a timeline opens the session: warm the decision pool.
            if let Some(rt) = &server.runtime {
                if params
                    .get("session_ids")
                    .and_then(Value::as_array)
                    .is_some_and(|ids| ids.iter().filter_map(Value::as_str).any(|id| id != "global"))
                {
                    rt.registry.decision.warm();
                }
            }
            let dispatcher = server.dispatcher.clone();
            let replay_device = device.clone();
            let replay = crate::blocking(move || {
                let resume = if baseline_resumable {
                    let checkpoint = params
                        .as_object_mut()
                        .and_then(|params| params.remove("baseline_checkpoint"))
                        .map(|value| {
                            let token = value.as_str().filter(|s| s.len() <= 512).ok_or_else(Error::invalid)?;
                            serde_json::from_str::<crate::replay::BaselineCheckpoint>(token)
                                .map_err(|_| Error::invalid())
                        })
                        .transpose()?;
                    Some(crate::replay::BaselineResume { checkpoint })
                } else {
                    None
                };
                let request = serde_json::from_value::<Subscribe>(params)?;
                dispatcher.begin_with_timeline(
                    &replay_device,
                    request,
                    live_deltas,
                    timeline_v1,
                    compact_baseline,
                    resume,
                )
            })
            .await;
            match replay {
                Ok(replay) => {
                    log_slow_request(&method, &id, device, received_at, started_at);
                    if !conn.send_reply(response(json!(id), Ok(replay.acceptance))).await? {
                        continue;
                    }
                    drain = !replay.notifications.is_empty() && replay.subscription.replay_pending();
                    for message in replay.notifications {
                        conn.send(message).await?;
                    }
                    last_replay = None;
                    subscription = Some(replay.subscription);
                    continue;
                }
                Err(e) => Err(e),
            }
        } else {
            normal = Some(Box::pin(async move {
                let started_at = Instant::now();
                let result = dispatch(server, device, &method, params).await;
                log_slow_request(&method, &id, device, received_at, started_at);
                response(json!(id), result)
            }));
            continue;
        };
        log_slow_request(&method, &id, device, received_at, started_at);
        if initialized {
            ready.store(true, Ordering::Release);
        }
        conn.send_reply(response(json!(id), result)).await?;
    }
}
