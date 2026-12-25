//! JSON-RPC over WebSocket: who may connect, what a request looks like, and the table of methods.

use crate::{auth, Error, Ingress, Result, Server};
use axum::{
    extract::{ws::WebSocketUpgrade, State},
    http::HeaderMap,
    response::Response,
    Extension, Json,
};
use harness_types::rpc::{MAX_WS_FRAME_BYTES, RPC_SUBPROTOCOL};
use serde_json::{json, Value};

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
mod connection;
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
mod writer;

pub(crate) use registry::dispatch;

// Application close codes of this protocol.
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
        .on_upgrade(move |socket| connection::run(socket, server, device)))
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
