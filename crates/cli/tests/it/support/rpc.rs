//! A browser as the server sees it: pairing over HTTP, calls over a WebSocket.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use harness_server::auth::now_ms;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type WsConn = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Only a hang takes this long.
const REPLY_LIMIT: Duration = Duration::from_secs(60);

/// A server on this computer.
pub fn local(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
}

/// The whole answer of the server, with its headers.
pub fn http_raw(server: SocketAddrV4, method: &str, path: &str, origin: Option<&str>, body: Option<&str>) -> String {
    let mut stream = TcpStream::connect(server).unwrap();
    stream.set_read_timeout(Some(REPLY_LIMIT)).unwrap();
    let origin = origin.map(|origin| format!("Origin: {origin}\r\n")).unwrap_or_default();
    let head = format!("{method} {path} HTTP/1.1\r\nHost: {server}\r\n{origin}Connection: close\r\n");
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
pub fn pair_web(server: SocketAddrV4, code_or_token: &str, label: &str) -> String {
    let origin = format!("http://{server}");
    let body = json!({"code_or_token": code_or_token, "label": label, "client_kind": "web"}).to_string();
    let reply = http_raw(server, "POST", "/auth/pair/consume", Some(&origin), Some(&body));
    let headers = reply.split("\r\n\r\n").next().unwrap_or("");
    let cookie = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("set-cookie").then(|| value.trim().split(';').next().unwrap_or("").to_owned())
    });
    cookie.unwrap_or_else(|| panic!("no set-cookie header: {reply}"))
}

/// As the browser that has the cookie.
pub async fn connect_ws(server: SocketAddrV4, cookie: &str) -> WsConn {
    connect_with(server, &[("origin", &format!("http://{server}")), ("cookie", cookie)]).await
}

/// As a program that has a token, for example the key of the server.
pub async fn connect_token(server: SocketAddrV4, token: &str) -> WsConn {
    connect_with(server, &[("authorization", &format!("Bearer {token}"))]).await
}

async fn connect_with(server: SocketAddrV4, headers: &[(&'static str, &str)]) -> WsConn {
    let mut request = format!("ws://{server}/rpc").into_client_request().unwrap();
    request.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    tokio_tungstenite::connect_async(request).await.unwrap().0
}

/// The first call on a connection. The answer tells what the server can do.
pub async fn hello(ws: &mut WsConn, name: &str) -> Value {
    let client = json!({
        "client": {"name": name, "version": "1.0"},
        "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
        "client_instance_id": name,
    });
    rpc_result(ws, "hello", "initialize", client).await
}

/// The field "command" of a call that changes something. The server runs a command with the same id only once.
pub fn cmd_env(id: &str) -> Value {
    json!({"id": id, "created_at_ms": now_ms()})
}

/// A command that no test sent before.
pub fn command() -> Value {
    static SENT: AtomicU32 = AtomicU32::new(0);
    cmd_env(&format!("command-{}", SENT.fetch_add(1, Ordering::Relaxed)))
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
