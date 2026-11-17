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
use harness_types::{DeviceScope, InitializeParams, RpcMethod};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Mutex, time::Duration};

// SPEC 没有分配关闭码，采用保守的应用码 / SPEC assigns no close codes; use conservative application codes.
pub const CLOSE_UNAUTHENTICATED: u16 = 4401;
pub const CLOSE_PROTOCOL: u16 = 4400;
pub const CLOSE_RESET: u16 = 4411;
struct Cached {
    hash: String,
    result: Value,
    at: i64,
}
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), canonical(&map[k])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        _ => value.clone(),
    }
}
pub struct RpcService {
    cache: Mutex<HashMap<(String, String), Cached>>,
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
            cache: Mutex::default(),
            instance_id: auth::random_secret().expect("OS entropy unavailable"),
        }
    }
    fn mutation(
        &self,
        server: &Server,
        device: &Device,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let command = params.get("command").ok_or_else(Error::invalid)?;
        let id = command
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(Error::invalid)?;
        let at = command
            .get("created_at_ms")
            .and_then(Value::as_i64)
            .ok_or_else(Error::invalid)?;
        let now = auth::now_ms();
        if at > now + 60_000 || at < now - 24 * 3600 * 1000 {
            return Err(Error::rpc(-32010, "COMMAND_EXPIRED"));
        }
        let hash =
            blake3::hash(serde_json::to_string(&canonical(&json!([method, params])))?.as_bytes())
                .to_hex()
                .to_string();
        let key = (device.id.clone(), id.to_owned());
        let mut cache = self.cache.lock().expect("RPC commands");
        if let Some(c) = cache.get(&key) {
            if c.hash != hash {
                return Err(Error::rpc(-32009, "COMMAND_CONFLICT"));
            }
            return Ok(c.result.clone());
        }
        let old=server.auth.store.read_with(|c| {
            let mut q=c.prepare("SELECT params_hash,accepted_result_json FROM command_dedupe WHERE device_id=?1 AND command_id=?2")?;let mut rows=q.query((&device.id,id))?;
            Ok(if let Some(r)=rows.next()? {Some((r.get::<_,String>(0)?,r.get::<_,String>(1)?))}else{None})
        })?;
        if let Some((old, result)) = old {
            if old != hash {
                return Err(Error::rpc(-32009, "COMMAND_CONFLICT"));
            }
            if method == "device.pair.create" {
                return Err(Error::rpc(-32010, "COMMAND_EXPIRED"));
            }
            return Ok(serde_json::from_str(&result)?);
        }
        let record = auth::RecordedCommand {
            device_id: device.id.clone(),
            id: id.to_owned(),
            method: method.to_owned(),
            hash: hash.clone(),
            at: now,
        };
        let result = match method {
            "device.pair.create" => {
                let scopes = serde_json::from_value(
                    params.get("scopes").cloned().ok_or_else(Error::invalid)?,
                )?;
                let ttl = params
                    .get("ttl_seconds")
                    .and_then(Value::as_i64)
                    .ok_or_else(Error::invalid)?;
                let (code, expires) = server
                    .auth
                    .create_pair_short_recorded(device, scopes, ttl, now, Some(record))?;
                // 手输短码 8 位 40 bit，一次性且短期；URL 片段不进请求行与日志 / 8-char one-shot code; the URL fragment never reaches the request line or logs.
                server.phone_pair_info(&code, expires)
            }
            "device.revoke" => {
                let id = params
                    .get("device_id")
                    .and_then(Value::as_str)
                    .ok_or_else(Error::invalid)?;
                server.auth.revoke_recorded(device, id, now, Some(record))?;
                json!({"revoked":true})
            }
            _ => return Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        };
        cache.retain(|_, c| now.saturating_sub(c.at) < 300_000);
        if cache.len() >= 4096 {
            if let Some(key) = cache.keys().next().cloned() {
                cache.remove(&key);
            }
        }
        cache.insert(
            key,
            Cached {
                hash,
                result: result.clone(),
                at: now,
            },
        );
        Ok(result)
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
                                let mut methods = vec!["event.subscribe","session.events","message.content","device.pair.create","device.list","device.revoke"];
                                if server.runtime.is_some() {
                                    methods.extend_from_slice(&[
                                        "session.create","session.list","session.get","session.update","session.archive","session.delete","session.revert","session.compact",
                                        "turn.send","turn.interrupt","prefetch.skip","permission.reply",
                                        "tier.list","tier.set","features.get","features.set",
                                        "chatgpt.status","chatgpt.login","chatgpt.import","chatgpt.logout","provider.list","provider.save","provider.check","provider.delete","model.list","model.set_enabled","decision.key.delete","usage.get","decision.get","decision.set","decision.warm","cache.keepalive.get","cache.keepalive.set",

                                    ]);
                                }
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
pub(crate) async fn dispatch(server: &Server, device: &Device, method: &str, params: Value) -> Result<Value> {
    let known = RpcMethod::ALL
        .iter()
        .find(|m| m.as_str() == method)
        .ok_or_else(|| Error::rpc(-32601, "METHOD_NOT_FOUND"))?;
    // 未装配的业务方法先做 scope 检查，再确定性拒绝，不伪造成功 / Unwired business methods check scope then fail deterministically, never fake success.
    let scope = match known.as_str() {
        "cache.keepalive.set" | "chatgpt.status" | "chatgpt.login" | "chatgpt.import" | "chatgpt.logout" | "decision.set" | "decision.key.delete" | "provider.save" | "provider.check" | "provider.delete" | "model.set_enabled" | "device.pair.create" | "device.list" | "device.revoke" | "tier.set" | "config.set"

        | "auth.login.start" | "auth.login.submit" | "auth.login.cancel" | "session.delete" => {
            DeviceScope::Manage
        }
        "workspace.restore.plan" | "workspace.restore.apply" | "daemon.control" => {
            DeviceScope::Exec
        }
        "permission.reply" => DeviceScope::Approve,
        "session.create" | "session.update" | "session.revert" | "session.compact"
        | "session.archive" | "turn.send" | "turn.interrupt" | "prefetch.skip" | "input.cancel" | "features.set"
        | "pin.toggle" | "job.cancel" | "ledger.update" => DeviceScope::Send,
        _ => DeviceScope::Read,
    };
    device.require(scope)?;
    match method {
        "device.pair.create" | "device.revoke" => {
            server.rpc.mutation(server, device, method, params)
        }
        "device.list" => {
            let items=server.auth.store.read_with(|c|{let mut q=c.prepare("SELECT id,label,scopes_json,created_at_ms,last_seen_at_ms,revoked_at_ms FROM device ORDER BY id")?;let mut rows=q.query([])?;let mut out=Vec::new();while let Some(r)=rows.next()? {out.push(json!({"id":r.get::<_,String>(0)?,"label":r.get::<_,String>(1)?,"scopes":serde_json::from_str::<Value>(&r.get::<_,String>(2)?)?,"created_at_ms":r.get::<_,i64>(3)?,"last_seen_ms":r.get::<_,Option<i64>>(4)?,"revoked_at_ms":r.get::<_,Option<i64>>(5)?}));}Ok(out)})?;
            Ok(json!({"items":items}))
        }
        "message.content" => server.dispatcher.message_content(params),
        "session.events" => {
            let session = params
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or_else(Error::invalid)?;
            if session == "global" {
                return Err(Error::invalid());
            }
            let after = params
                .get("after_seq")
                .map(|v| {
                    v.as_str()
                        .ok_or_else(Error::invalid)
                        .and_then(crate::replay::decimal)
                })
                .transpose()?
                .unwrap_or(0);
            let before = params
                .get("before_seq")
                .map(|v| {
                    v.as_str()
                        .ok_or_else(Error::invalid)
                        .and_then(crate::replay::decimal)
                })
                .transpose()?;
            let limit = params
                .get("limit")
                .map(|v| v.as_u64().ok_or_else(Error::invalid))
                .transpose()?
                .unwrap_or(100);
            if limit == 0 || limit > 500 {
                return Err(Error::invalid());
            }
            let events = server
                .auth
                .store
                .list_events(session, after, limit as u32)?;
            let events:Vec<_>=events.into_iter().filter(|e|before.is_none_or(|b|e.seq<b)).map(|e|{let mut event=json!({"event_id":e.event_id,"stream_id":e.stream_id,"seq":e.seq.to_string(),"gseq":e.gseq.to_string(),"type":e.event_type,"event_version":e.event_version,"at_ms":e.at_ms,"run_id":e.run_id,"data":e.payload_json});server.dispatcher.project_event(&mut event)?;Ok(event)}).collect::<Result<Vec<_>>>()?;
            let through = server
                .auth
                .store
                .get_stream_last_seq(session)?
                .ok_or_else(Error::not_found)?;
            Ok(
                json!({"events":events,"through_seq":through.to_string(),"next_cursor":events.last().and_then(|e|e.get("seq"))}),
            )
        }
        "session.create" => match &server.runtime {
            Some(rt) => {
                let title = params
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("New Session")
                    .to_owned();
                let result = rt.session_create(device, params)?;
                if let Some(sid) = result.get("session_id").and_then(Value::as_str) {
                    // 目录事件写失败不影响建会话；重连后的 session.list 仍能补齐
                    // A failed directory event never fails the create; reconnect reconciliation still covers it.
                    let _ = server
                        .dispatcher
                        .publish_session_listed(sid, &title, auth::now_ms());
                }
                Ok(result)
            }
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "session.list" => match &server.runtime {
            Some(rt) => rt.session_list(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "session.get" => match &server.runtime {
            Some(rt) => {
                // 打开会话后预热决策连接（异步、节流）/ Opening a session warms the decision pool (async, throttled).
                let result = rt.session_get(params)?;
                rt.registry.decision.warm();
                Ok(result)
            }
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "session.revert" | "session.compact" => match &server.runtime {
            Some(rt) => rt.session_context_mutate(device, known.as_str(), params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "session.update" => match &server.runtime {
            Some(rt) => rt.session_update(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "session.archive" => match &server.runtime {
            Some(rt) => rt.session_archive(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "session.delete" => match &server.runtime {
            Some(rt) => rt.session_delete(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "turn.send" => match &server.runtime {
            Some(rt) => rt.turn_send(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "prefetch.skip" => match &server.runtime {
            Some(rt) => rt.prefetch_skip(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "turn.interrupt" => match &server.runtime {
            Some(rt) => rt.turn_interrupt(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "permission.reply" => match &server.runtime {
            Some(rt) => rt.permission_reply(device, params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "tier.list" => match &server.runtime {
            Some(rt) => rt.tier_list(),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "tier.set" => match &server.runtime {
            Some(rt) => rt.tier_set(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "features.get" => match &server.runtime {
            Some(rt) => rt.features_get(params),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "features.set" => match &server.runtime {
            Some(rt) => rt.features_set(device, params).await,
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "chatgpt.status" | "chatgpt.login" | "chatgpt.import" | "chatgpt.logout" => match &server.runtime {
            Some(rt) => rt.chatgpt_command(device,method,params).await,
            None => Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED")),
        },
        "usage.get" => match &server.runtime {
            Some(rt) => {if let Some(bridge)=rt.registry.claude_bridge(){bridge.refresh_usage().await;} rt.usage_get(params)},
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "cache.keepalive.get" => match &server.runtime {Some(rt)=>Ok(rt.registry.cache_keepalive_get()),None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        "cache.keepalive.set" => match &server.runtime {Some(rt)=>rt.registry.cache_keepalive_set(device,params),None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        "model.set_enabled" => match &server.runtime {Some(rt)=>rt.model_set_enabled(device,params).await,None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        "provider.delete" => match &server.runtime {Some(rt)=>rt.provider_delete(device,params).await,None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        "decision.key.delete" => match &server.runtime {Some(rt)=>rt.registry.decision_key_delete(device,params),None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},

        "decision.get" => match &server.runtime {Some(rt)=>Ok(rt.registry.decision_get()),None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        "decision.set" => match &server.runtime {Some(rt)=>rt.registry.decision_set(device,params),None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        // 前端聚焦输入框时触发：只做节流后的异步预热，立即返回 / Focus-triggered, throttled, async warm-up.
        "decision.warm" => match &server.runtime {Some(rt)=>{rt.registry.decision.warm();Ok(json!({"ok":true}))},None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        "provider.save" => match &server.runtime {Some(rt)=>rt.provider_save(device,params).await,None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        "provider.check" => match &server.runtime {Some(rt)=>rt.provider_check(device,params).await,None=>Err(Error::rpc(-32007,"CAPABILITY_UNSUPPORTED"))},
        "provider.list" => match &server.runtime {
            Some(rt) => Ok(rt.provider_list()),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        "model.list" => match &server.runtime {
            Some(rt) => Ok(rt.model_list(params)),
            None => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        },
        _ => Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
    }
}
