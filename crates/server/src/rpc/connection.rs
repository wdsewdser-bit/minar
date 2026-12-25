//! One WebSocket connection: the handshake, its requests in wire order, and the events it subscribed to.

use super::{
    dispatch, parse, registry, response,
    writer::{CloseReason, Connection},
};
use crate::{
    auth::{self, Device},
    replay::{Subscribe, Subscription},
    Error, Server,
};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{future::BoxFuture, stream::FuturesUnordered, Stream, StreamExt};
use harness_types::{events::LIVE_BLOCK_DELTA_V1, rpc::MAX_WS_FRAME_BYTES, InitializeParams};
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

#[cfg(test)]
mod tests;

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

// Read scope alone does not rule out connection state or side effects.
// In particular session.get can enqueue a decision warm-up audit write.
pub(super) fn is_parallel_read(method: &str) -> bool {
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

async fn dispatch_parallel_read(
    server: Server,
    device: Device,
    id: String,
    method: String,
    params: Value,
    received_at: Instant,
) -> Result<Value, CloseReason> {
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
                waiting = Some((frame, received_at));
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
) -> Result<(), CloseReason> {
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
    // Drain a pending replay without waiting for the tick, but only while pages make progress.
    let mut drain = false;
    loop {
        let (id, method, mut params, received_at) = {
            tokio::select! {
            _ = conn.revoked.changed() => return Err(CloseReason::Unauthenticated),
            _ = tokio::time::sleep_until(deadline), if !initialized => return Err(CloseReason::InitTimeout),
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
