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
use harness_types::InitializeParams;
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
async fn send(
    socket: &mut WebSocket,
    value: Value,
    revoked: &mut tokio::sync::watch::Receiver<bool>,
    expires: Option<i64>,
) -> bool {
    let text = value.to_string();
    if text.len() > MAX_WS_FRAME_BYTES {
        return false;
    }
    send_frame(socket, Message::Text(text.into()), Some(revoked), expires).await
}
// 所有发送共用超时；普通帧与吊销竞争，终止 Close 最多等待一秒 / All sends share deadlines; ordinary frames race revocation, terminal Close gets at most one second.
async fn send_frame(
    socket: &mut WebSocket,
    message: Message,
    revoked: Option<&mut tokio::sync::watch::Receiver<bool>>,
    expires: Option<i64>,
) -> bool {
    let timeout = if matches!(message, Message::Close(_)) {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(2)
    };
    let Some(revoked) = revoked else {
        return matches!(
            tokio::time::timeout(timeout, socket.send(message)).await,
            Ok(Ok(()))
        );
    };
    if *revoked.borrow() || expires.is_some_and(|e| auth::now_ms() >= e) {
        return false;
    }
    let delay = expires
        .map(|e| Duration::from_millis(e.saturating_sub(auth::now_ms()).max(0) as u64))
        .unwrap_or(Duration::from_secs(24 * 3600 * 365));
    tokio::select! {biased;
        _=revoked.changed()=>false,
        _=tokio::time::sleep(delay),if expires.is_some()=>false,
        result=tokio::time::timeout(timeout,socket.send(message))=>matches!(result,Ok(Ok(())))
    }
}
async fn close_failure(
    socket: &mut WebSocket,
    revoked: &tokio::sync::watch::Receiver<bool>,
    expires: Option<i64>,
) {
    let code = if *revoked.borrow() || expires.is_some_and(|e| auth::now_ms() >= e) {
        CLOSE_UNAUTHENTICATED
    } else {
        CLOSE_RESET
    };
    close(socket, code).await;
}
async fn close(socket: &mut WebSocket, code: u16) {
    let _ = send_frame(
        socket,
        Message::Close(Some(CloseFrame {
            code,
            reason: "connection closed".into(),
        })),
        None,
        None,
    )
    .await;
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
async fn run(mut socket: WebSocket, server: Server, device: Device) {
    let mut revoked = server.auth.watch(&device);
    if server.auth.current(&device, auth::now_ms()).is_err() || *revoked.borrow() {
        close(&mut socket, CLOSE_UNAUTHENTICATED).await;
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut initialized = false;
    let mut subscription: Option<Subscription> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {biased;
            _=revoked.changed()=>{close(&mut socket,CLOSE_UNAUTHENTICATED).await;break;},
            _=tokio::time::sleep_until(deadline),if !initialized=>{close(&mut socket,CLOSE_PROTOCOL).await;break;},
            _=tick.tick()=>{
                if server.auth.current(&device,auth::now_ms()).is_err() {close(&mut socket,CLOSE_UNAUTHENTICATED).await;break;}
                if let Some(sub)=subscription.as_mut() {
                    match server.dispatcher.poll(sub) {Ok(messages)=>{for message in messages {if !send(&mut socket,message,&mut revoked,device.expires_at_ms).await {close_failure(&mut socket,&revoked,device.expires_at_ms).await;return;}}},Err(_)=>{close_failure(&mut socket,&revoked,device.expires_at_ms).await;break;}}
                }
            },
            message=socket.recv()=>{
                let text=match message {Some(Ok(Message::Text(t)))=>t,Some(Ok(Message::Ping(t)))=>{if !send_frame(&mut socket,Message::Pong(t),Some(&mut revoked),device.expires_at_ms).await {close_failure(&mut socket,&revoked,device.expires_at_ms).await;break;}continue;},Some(Ok(Message::Pong(_)))=>continue,Some(Ok(Message::Close(_)))|None|Some(Err(_))=>break,_=>{close(&mut socket,CLOSE_PROTOCOL).await;break;}};
                let (id,method,params)=match parse(&text) {Ok(r)=>r,Err(e)=>{if !send(&mut socket,response(Value::Null,Err(e)),&mut revoked,device.expires_at_ms).await{close_failure(&mut socket,&revoked,device.expires_at_ms).await;break;}continue;}};
                if server.auth.current(&device,auth::now_ms()).is_err(){close(&mut socket,CLOSE_UNAUTHENTICATED).await;break;}
                let result=if !initialized {
                    if method!="initialize" {Err(Error::rpc(-32600,"INVALID_REQUEST"))}else if params.as_object().is_some_and(|p|p.keys().any(|k|!matches!(k.as_str(),"client"|"protocol"|"features"|"client_instance_id"))) {Err(Error::invalid())}else{
                        match serde_json::from_value::<InitializeParams>(params.clone()) {
                            Ok(p) if p.protocol.major==1 && p.protocol.min_minor==0 && p.protocol.max_minor>=p.protocol.min_minor=>{
                                initialized=true;
                                let methods = registry::advertised_methods(server.runtime.is_some());
                                Ok(json!({"server_instance_id":server.rpc.instance_id,"protocol":{"major":1,"minor":0},"device":{"id":device.id,"scopes":device.scopes},"limits":{"max_frame_bytes":MAX_WS_FRAME_BYTES},"capabilities":{"methods":methods,"ephemeral_blocks_v1":true},"log_epoch":server.dispatcher.log_epoch}))
                            },Ok(_)=>Err(Error::rpc(-32003,"VERSION_UNSUPPORTED")),Err(_)=>Err(Error::invalid())
                        }
                    }
                }else if method=="initialize" {Err(Error::rpc(-32600,"INVALID_REQUEST"))}
                else if method=="event.subscribe" {
                    // 订阅会话（打开会话）时预热决策连接 / Subscribing to sessions opens them: warm the pool.
                    if let Some(rt)=&server.runtime {
                        if params.get("session_ids").and_then(Value::as_array).is_some_and(|ids|ids.iter().filter_map(Value::as_str).any(|id|id!="global")) {
                            rt.registry.decision.warm();
                        }
                    }
                    let replay=serde_json::from_value::<Subscribe>(params.clone()).map_err(Error::from).and_then(|r|server.dispatcher.begin(&device,r));
                    match replay {Ok(replay)=>{
                        if !send(&mut socket,response(json!(id),Ok(replay.acceptance)),&mut revoked,device.expires_at_ms).await {close_failure(&mut socket,&revoked,device.expires_at_ms).await;break;}
                        for message in replay.notifications {if !send(&mut socket,message,&mut revoked,device.expires_at_ms).await {close_failure(&mut socket,&revoked,device.expires_at_ms).await;return;}}
                        let mut sub=replay.subscription;
                        while sub.replay_pending() {
                            // 每批发完才读下一页，内存不随历史增长 / Fetch the next page only after sending this bounded batch.
                            let messages=match server.dispatcher.poll(&mut sub) {Ok(m)=>m,Err(_)=>{close_failure(&mut socket,&revoked,device.expires_at_ms).await;return;}};
                            for message in messages {if !send(&mut socket,message,&mut revoked,device.expires_at_ms).await {close_failure(&mut socket,&revoked,device.expires_at_ms).await;return;}}
                        }
                        subscription=Some(sub);continue;
                    },Err(e)=>Err(e)}
                }else{dispatch(&server,&device,&method,params).await};
                if !send(&mut socket,response(json!(id),result),&mut revoked,device.expires_at_ms).await {close_failure(&mut socket,&revoked,device.expires_at_ms).await;break;}
            }
        }
    }
}
