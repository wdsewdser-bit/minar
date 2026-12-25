//! A browser as the server sees it: pairing over HTTP, calls over a WebSocket.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use harness_server::auth::now_ms;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type WsConn = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Only a hang takes this long.
const REPLY_LIMIT: Duration = Duration::from_secs(60);

/// The whole answer of the server on this computer, with its headers.
pub fn http_raw(port: u16, method: &str, path: &str, origin: Option<&str>, body: Option<&str>) -> String {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream.set_read_timeout(Some(REPLY_LIMIT)).unwrap();
    let origin = origin.map(|origin| format!("Origin: {origin}\r\n")).unwrap_or_default();
    let head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{origin}Connection: close\r\n");
    let request = match body {
        Some(body) => {
            format!("{head}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        }
        None => format!("{head}\r\n"),
    };
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

/// Pairs as a browser and returns its cookie.
pub fn pair_web(port: u16, code_or_token: &str, label: &str) -> String {
    let origin = format!("http://127.0.0.1:{port}");
    let body = json!({"code_or_token": code_or_token, "label": label, "client_kind": "web"}).to_string();
    let reply = http_raw(port, "POST", "/auth/pair/consume", Some(&origin), Some(&body));
    let headers = reply.split("\r\n\r\n").next().unwrap_or("");
    let cookie = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("set-cookie").then(|| value.trim().split(';').next().unwrap_or("").to_owned())
    });
    cookie.unwrap_or_else(|| panic!("no set-cookie header: {reply}"))
}

pub async fn connect_ws(port: u16, cookie: &str) -> WsConn {
    let mut request = format!("ws://127.0.0.1:{port}/rpc").into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert("origin", format!("http://127.0.0.1:{port}").parse().unwrap());
    headers.insert("cookie", cookie.parse().unwrap());
    headers.insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

/// The field "command" of a call that changes something.
pub fn cmd_env(id: &str) -> Value {
    json!({"id": id, "created_at_ms": now_ms()})
}

/// The reply to a call, and the notifications that came before it.
pub async fn rpc_call(ws: &mut WsConn, id: &str, method: &str, params: Value) -> (Value, Vec<Value>) {
    let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
    ws.send(Message::Text(frame.into())).await.unwrap();
    let mut notifications = Vec::new();
    loop {
        let message = tokio::time::timeout(REPLY_LIMIT, ws.next())
            .await
            .unwrap_or_else(|_| panic!("no reply to {method}; before it came {notifications:?}"))
            .expect("the connection is open")
            .expect("a frame");
        let Message::Text(text) = message else { continue };
        let frame: Value = serde_json::from_str(&text).unwrap();
        if frame["id"] == id {
            return (frame, notifications);
        }
        notifications.push(frame);
    }
}

/// The result of a call that must succeed.
pub async fn rpc_result(ws: &mut WsConn, id: &str, method: &str, params: Value) -> Value {
    let (reply, _) = rpc_call(ws, id, method, params).await;
    assert!(reply["error"].is_null(), "{method}: {reply}");
    reply["result"].clone()
}
