//! One WebSocket connection: the handshake, its requests in wire order, and the events it subscribed to.

use super::{
    dispatch, parse,
    registry::{self, Route},
    response,
    writer::{CloseReason, Connection},
};
use crate::{
    auth::{self, Device},
    replay::{BaselineResume, Replay, Subscribe, SubscribeOptions},
    Error, Server,
};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{future::BoxFuture, stream::FuturesUnordered, Stream, StreamExt};
use harness_types::{events::LIVE_BLOCK_DELTA_V1, rpc::MAX_WS_FRAME_BYTES, DeviceScope, InitializeParams, RpcMethod};
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

mod feed;
#[cfg(test)]
mod tests;

use feed::Feed;

pub(super) const ROUTES: &[Route] = &[
    Route::connection(RpcMethod::Initialize, DeviceScope::Read),
    Route::connection(RpcMethod::EventSubscribe, DeviceScope::Read),
];

const SLOW_REQUEST_THRESHOLD: Duration = Duration::from_millis(500);
// Reads under way, those that wait for a slot included. Later requests wait once it is reached.
const PARALLEL_READ_CAP: usize = 16;
const BASELINE_GZIP_V1: &str = "baseline_gzip_v1";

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

/// Only a definite "not authenticated" may log the page out: 4401 also stops it from reconnecting.
fn auth_close(error: Error) -> CloseReason {
    if error.code == Error::unauthenticated().code {
        CloseReason::Unauthenticated
    } else {
        CloseReason::AuthLookupFailed
    }
}

async fn check_current(server: &Server, device: &Device) -> Result<(), CloseReason> {
    let auth = server.auth.clone();
    let device = device.clone();
    crate::blocking(move || auth.current(&device, auth::now_ms())).await.map_err(auth_close)
}

async fn check_initial_auth(
    server: &Server,
    device: &Device,
    deadline: tokio::time::Instant,
) -> Result<(), CloseReason> {
    tokio::time::timeout_at(deadline, check_current(server, device)).await.map_err(|_| CloseReason::InitTimeout)?
}

async fn dispatch_parallel_read(server: Server, device: Device, request: Request) -> Result<Value, CloseReason> {
    let Request { id, method, params, received_at } = request;
    let Ok(permit) = server.rpc_read_slots.clone().acquire_owned().await else {
        return Ok(response(json!(id), Err(Error::internal())));
    };
    let request_id = id.clone();
    let result = tokio::task::spawn_blocking(move || {
        // The job owns the slot even if the connection drops its JoinHandle.
        let _permit = permit;
        server.auth.current(&device, auth::now_ms()).map_err(auth_close)?;
        let started_at = Instant::now();
        let result = registry::dispatch_parallel(&server, &device, &method, params);
        log_slow_request(&method, &request_id, &device, received_at, started_at);
        Ok(response(json!(request_id), result))
    })
    .await;
    result.unwrap_or_else(|_| Ok(response(json!(id), Err(Error::internal()))))
}

pub(super) async fn run(socket: WebSocket, server: Server, device: Device) {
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

/// Reads requests independently of the writer, so that a replay or a slow socket cannot delay an authorized
/// stop. Requests are admitted in wire order; allowlisted reads can finish out of order and interleave
/// with replay pages.
async fn receive_requests<E>(
    mut source: impl Stream<Item = Result<Message, E>> + Unpin,
    server: &Server,
    device: &Device,
    initialized: &AtomicBool,
    frames_received: &AtomicU64,
    incoming: mpsc::Sender<(Message, Instant)>,
    outgoing: mpsc::Sender<Value>,
) -> Result<(), CloseReason> {
    let mut stops = FuturesUnordered::new();
    // The request that found the queue full. Nothing more is read until it has its place: that slows the
    // peer down, where a reset would cut a healthy connection. The stops under way go on meanwhile.
    let mut waiting = None;
    loop {
        tokio::select! {
            Some(reply) = stops.next(), if !stops.is_empty() => {
                if outgoing.send(reply).await.is_err() { return Ok(()); }
            }
            place = incoming.reserve(), if waiting.is_some() => {
                let (Ok(place), Some(request)) = (place, waiting.take()) else { return Ok(()) };
                place.send(request);
            }
            frame = source.next(), if waiting.is_none() => {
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
                                stops.push(Request { id, method, params, received_at }.run(server, device));
                                continue;
                            }
                        }
                    }
                }
                waiting = Some((frame, received_at));
            }
        }
    }
}

/// What the client said it understands.
struct Client {
    live_deltas: bool,
    timeline: bool,
    compact_baseline: bool,
    resumable_baseline: bool,
    gzip: bool,
}

impl Client {
    /// Checks the parameters of `initialize`.
    fn accept(params: Value) -> crate::Result<Self> {
        let known = ["client", "protocol", "features", "client_instance_id"];
        if params.as_object().is_some_and(|params| params.keys().any(|key| !known.contains(&key.as_str()))) {
            return Err(Error::invalid());
        }
        let params: InitializeParams = serde_json::from_value(params).map_err(|_| Error::invalid())?;
        if params.protocol.major != 1 || params.protocol.min_minor != 0 {
            return Err(Error::rpc(-32003, "VERSION_UNSUPPORTED"));
        }
        let understands = |feature: &str| params.features.iter().any(|f| f == feature);
        Ok(Self {
            live_deltas: understands(LIVE_BLOCK_DELTA_V1),
            timeline: understands(crate::replay::TIMELINE_WINDOW_V1),
            compact_baseline: understands(crate::replay::BASELINE_COMPACT_V1),
            resumable_baseline: understands(crate::replay::BASELINE_RESUME_V1),
            gzip: understands(BASELINE_GZIP_V1),
        })
    }
}

fn greeting(server: &Server, device: &Device) -> Value {
    json!({
        "server_instance_id": server.rpc.instance_id,
        "protocol": {"major": 1, "minor": 0},
        "device": {"id": device.id, "scopes": device.scopes},
        "limits": {"max_frame_bytes": MAX_WS_FRAME_BYTES},
        "capabilities": {
            "methods": registry::offered(server),
            "ephemeral_blocks_v1": true,
            "live_block_delta_v1": true,
            "timeline_window_v1": true,
            "baseline_resume_v1": true,
            "baseline_compact_v1": true,
            "baseline_gzip_v1": true,
        },
        "log_epoch": server.dispatcher.log_epoch,
    })
}

async fn subscribe(server: &Server, device: &Device, client: &Client, mut params: Value) -> crate::Result<Replay> {
    // Whoever follows a session is likely to need the decision service soon.
    let follows_a_session = |ids: &Vec<Value>| ids.iter().filter_map(Value::as_str).any(|id| id != "global");
    if let Some(rt) = &server.runtime {
        if params["session_ids"].as_array().is_some_and(follows_a_session) {
            rt.registry.decision.warm();
        }
    }
    let mut options = SubscribeOptions {
        live_deltas: client.live_deltas,
        timeline_v1: client.timeline,
        compact_baseline: client.compact_baseline,
        baseline_resume: None,
    };
    let resumable = client.resumable_baseline;
    let dispatcher = server.dispatcher.clone();
    let device = device.clone();
    crate::blocking(move || {
        if resumable {
            let checkpoint = params.as_object_mut().and_then(|params| params.remove("baseline_checkpoint"));
            let checkpoint = checkpoint.map(|token| {
                let token = token.as_str().filter(|token| token.len() <= 512).ok_or_else(Error::invalid)?;
                serde_json::from_str(token).map_err(|_| Error::invalid())
            });
            options.baseline_resume = Some(BaselineResume { checkpoint: checkpoint.transpose()? });
        }
        let request: Subscribe = serde_json::from_value(params)?;
        dispatcher.begin(&device, request, options)
    })
    .await
}

struct Request {
    id: String,
    method: String,
    params: Value,
    received_at: Instant,
}

impl Request {
    async fn run(self, server: &Server, device: &Device) -> Value {
        let started_at = Instant::now();
        let result = dispatch(server, device, &self.method, self.params).await;
        log_slow_request(&self.method, &self.id, device, self.received_at, started_at);
        response(json!(self.id), result)
    }
}

async fn serve(
    conn: &mut Connection<'_>,
    server: &Server,
    ready: &AtomicBool,
    requests: &mut mpsc::Receiver<(Message, Instant)>,
    interrupts: &mut mpsc::Receiver<Value>,
) -> Result<(), CloseReason> {
    let device = conn.device;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    check_initial_auth(server, device, deadline).await?;
    if conn.is_revoked() {
        return Err(CloseReason::Unauthenticated);
    }
    let mut client: Option<Client> = None;
    let mut feed = Feed::new(server.dispatcher.clone());
    let mut running: Option<BoxFuture<'_, Value>> = None;
    let mut reads = FuturesUnordered::new();
    let mut last_auth_check = tokio::time::Instant::now();
    loop {
        let request = tokio::select! {
            _ = conn.revoked.changed() => return Err(CloseReason::Unauthenticated),
            _ = tokio::time::sleep_until(deadline), if client.is_none() => return Err(CloseReason::InitTimeout),
            // One page per turn of the loop, so that revocation, stops and replies come in between.
            () = feed.due() => {
                if device.expires_at_ms.is_some_and(|expires| expires <= auth::now_ms()) {
                    return Err(CloseReason::Unauthenticated);
                }
                let recheck = last_auth_check.elapsed() >= Duration::from_secs(2);
                if recheck {
                    check_current(server, device).await?;
                    last_auth_check = tokio::time::Instant::now();
                }
                for message in feed.page(recheck).await? {
                    conn.send(message).await?;
                }
                continue;
            }
            Some(reply) = interrupts.recv() => { conn.send_reply(reply).await?; continue; }
            Some(reply) = reads.next(), if !reads.is_empty() => { conn.send_reply(reply?).await?; continue; }
            reply = async { running.as_mut().expect("a request runs").await }, if running.is_some() => {
                running = None;
                conn.send_reply(reply).await?;
                continue;
            }
            // Nothing is taken while a request runs: a read that the client sent after a write on this
            // connection must see that write.
            request = requests.recv(), if running.is_none() && reads.len() < PARALLEL_READ_CAP => {
                let (text, received_at) = match request {
                    Some((Message::Text(text), received_at)) => (text, received_at),
                    Some(_) => return Err(CloseReason::Protocol),
                    None => return Ok(()),
                };
                match parse(&text) {
                    Ok((id, method, params)) => Request { id, method, params, received_at },
                    Err(error) => {
                        conn.send_reply(response(Value::Null, Err(error))).await?;
                        continue;
                    }
                }
            }
        };
        if client.is_some() && registry::is_parallel(&request.method) {
            reads.push(dispatch_parallel_read(server.clone(), device.clone(), request));
            continue;
        }
        match client {
            None => check_initial_auth(server, device, deadline).await?,
            Some(_) => check_current(server, device).await?,
        }
        if conn.is_revoked() {
            return Err(CloseReason::Unauthenticated);
        }
        let started_at = Instant::now();
        let Request { id, method, params, received_at } = request;
        let result = match (&client, method.as_str()) {
            (None, "initialize") => Client::accept(params).map(|accepted| {
                conn.gzip = accepted.gzip;
                client = Some(accepted);
                ready.store(true, Ordering::Release);
                greeting(server, device)
            }),
            (None, _) | (Some(_), "initialize") => Err(Error::rpc(-32600, "INVALID_REQUEST")),
            (Some(client), "event.subscribe") => match subscribe(server, device, client, params).await {
                Ok(replay) => {
                    log_slow_request(&method, &id, device, received_at, started_at);
                    if conn.send_reply(response(json!(id), Ok(replay.acceptance))).await? {
                        feed.start(replay.subscription, &replay.notifications);
                        for message in replay.notifications {
                            conn.send(message).await?;
                        }
                    }
                    continue;
                }
                Err(error) => Err(error),
            },
            (Some(_), _) => {
                running = Some(Box::pin(Request { id, method, params, received_at }.run(server, device)));
                continue;
            }
        };
        log_slow_request(&method, &id, device, received_at, started_at);
        conn.send_reply(response(json!(id), result)).await?;
    }
}
