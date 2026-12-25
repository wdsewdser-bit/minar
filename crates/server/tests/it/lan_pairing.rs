//! The entry from the local network, the pairing that works once, and the revocation of devices.
use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use futures_util::{SinkExt, StreamExt};
use harness_server::{
    auth::{self, Allowlist, Device, PairSource},
    rpc::CLOSE_UNAUTHENTICATED,
    Ingress, Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::{DeviceScope, WorkspaceId};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::time::Duration;
use tempfile::TempDir;
use tokio_tungstenite::{
    tungstenite::{self, client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
use tower::ServiceExt;

/// Sessions of servers on different ports of one host do not overwrite each other: the port is in the name.
const COOKIE_NAME: &str = "harness_session_8787";
const LAN_HOST: &str = "192.168.1.6:8787";
const LAN_ORIGIN: &str = "http://192.168.1.6:8787";
const LOOPBACK_HOST: &str = "127.0.0.1:8787";
const LOOPBACK_ORIGIN: &str = "http://127.0.0.1:8787";

struct Fixture {
    server: Server,
    token: String,
    admin: Device,
    _dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::new(dir.path().join("data"));
        config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
        let store = Store::open(config).unwrap();
        let token = auth::load_or_create_key(&dir.path().join("auth")).unwrap();
        let allowlist = Allowlist::new(
            vec![LOOPBACK_HOST.into(), LAN_HOST.into()],
            vec![LOOPBACK_ORIGIN.into(), LAN_ORIGIN.into()],
        )
        .unwrap();
        let server = Server::new(store, allowlist).unwrap();
        server.auth.bootstrap(&token, 1000).unwrap();
        let admin = server.auth.by_token(&token, 1000).unwrap();
        Self { server, token, admin, _dir: dir }
    }

    fn headers(&self, host: &str, origin: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("host", host.parse().unwrap());
        if let Some(o) = origin {
            h.insert("origin", o.parse().unwrap());
        }
        h
    }

    async fn http(
        &self,
        lan: bool,
        method: &str,
        path: &str,
        host: &str,
        origin: Option<&str>,
        cookie: Option<&str>,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut req =
            Request::builder().method(method).uri(path).header("host", host).header("content-type", "application/json");
        if let Some(o) = origin {
            req = req.header("origin", o);
        } else if method == "GET" && path == "/auth/session" {
            req = req.header("sec-fetch-site", "same-origin");
        }
        if let Some(c) = cookie {
            // Callers pass the device token; the header is built here.
            req = req.header("cookie", format!("harness_session_{}={c}", host.rsplit(':').next().unwrap()));
        }
        let router = if lan { self.server.clone().router_lan() } else { self.server.clone().router() };
        let res = router.oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, value)
    }

    fn pair(&self, scopes: Vec<DeviceScope>, ttl: i64, at: i64) -> String {
        let (code, _) = self.server.auth.create_pair(&self.admin, scopes, ttl, at, None).unwrap();
        code
    }
}

#[tokio::test]
async fn local_login_is_short_lived_single_use_and_listener_bound() {
    let f = Fixture::new();
    let at = auth::now_ms();
    let expired = f.server.auth.issue_local_login(at - 60_000).unwrap();
    let (status, _, body) = f
        .http(
            false,
            "POST",
            "/auth/local/consume",
            LOOPBACK_HOST,
            Some(LOOPBACK_ORIGIN),
            None,
            json!({"token":expired}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!body.to_string().contains(&expired));
    let token = f.server.auth.issue_local_login(at).unwrap();
    for origin in [LOOPBACK_ORIGIN, LAN_ORIGIN] {
        let (status, _, _) = f
            .http(true, "POST", "/auth/local/consume", LOOPBACK_HOST, Some(origin), None, json!({"token":token}))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    // Normal pairing must not bypass the local-token ingress restriction.
    let (status, _, _) = f
        .http(
            true,
            "POST",
            "/auth/pair/consume",
            LAN_HOST,
            Some(LAN_ORIGIN),
            None,
            json!({"code_or_token":token,"label":"phone","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, headers, grant) = f
        .http(false, "POST", "/auth/local/consume", LOOPBACK_HOST, Some(LOOPBACK_ORIGIN), None, json!({"token":token}))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(grant["scopes"].as_array().unwrap().contains(&json!("manage")));
    let cookie = headers["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("Max-Age=34560000"));
    assert!(cookie.contains("HttpOnly; SameSite=Strict"));
    assert!(!grant.to_string().contains(&token));
    let (status, _, _) = f
        .http(false, "POST", "/auth/local/consume", LOOPBACK_HOST, Some(LOOPBACK_ORIGIN), None, json!({"token":token}))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, body) = f
        .http(
            false,
            "POST",
            "/auth/local/consume",
            LOOPBACK_HOST,
            Some(LOOPBACK_ORIGIN),
            None,
            json!({token.clone():"unexpected"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.to_string().contains(&token));
    let old = f.server.auth.issue_local_login(at).unwrap();
    let _new = f.server.auth.issue_local_login(at).unwrap();
    assert!(f.server.auth.consume_local_login(&old, true, None, at).is_err());
}

#[tokio::test]
async fn durable_cookie_renews_daily_and_revocation_is_immediate() {
    let f = Fixture::new();
    let at = auth::now_ms();
    let code = f.pair(vec![DeviceScope::Read], 120, at);
    let (status, headers, grant) = f
        .http(
            true,
            "POST",
            "/auth/pair/consume",
            LAN_HOST,
            Some(LAN_ORIGIN),
            None,
            json!({"code_or_token":code,"label":"phone","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("Max-Age=34560000"));
    let token = cookie.split(';').next().unwrap().split_once('=').unwrap().1;
    let (status, headers, _) = f.http(true, "GET", "/auth/session", LAN_HOST, None, Some(token), Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key("set-cookie"));
    let id = grant["device_id"].as_str().unwrap().to_owned();
    // Advance the persisted renewal clock without waiting a day.
    f.server
        .auth
        .store
        .write_with({
            let id = id.clone();
            move |tx, _| {
                tx.execute(
                    "UPDATE device SET last_seen_at_ms=?2 WHERE id=?1",
                    (&id, at - auth::COOKIE_RENEW_MS - 1000),
                )?;
                Ok(())
            }
        })
        .unwrap();
    let (status, headers, _) = f.http(true, "GET", "/auth/session", LAN_HOST, None, Some(token), Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers["set-cookie"].to_str().unwrap().contains("Max-Age=34560000"));
    // Fresh router/connection authenticates without a session cache.
    let (status, headers, _) = f.http(true, "GET", "/auth/session", LAN_HOST, None, Some(token), Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key("set-cookie"));
    let restarted = auth::Auth::new(f.server.auth.store.clone());
    let mut headers = HeaderMap::new();
    headers.insert("cookie", format!("{COOKIE_NAME}={token}").parse().unwrap());
    assert!(restarted.renew_cookie(&headers, Ingress { lan: true }, auth::now_ms()).unwrap().is_none());
    f.server.auth.revoke(&f.admin, &id, auth::now_ms(), None).unwrap();
    let (status, headers, _) = f.http(true, "GET", "/auth/session", LAN_HOST, None, Some(token), Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key("set-cookie"));
}

#[tokio::test]
async fn unavailable_lan_keeps_real_loopback_healthy_and_shutdown_cancels_retry() {
    let f = Fixture::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let (ready, started) = tokio::sync::oneshot::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = f.server.clone();
    let task = tokio::spawn(server.serve_lan_ready(
        port,
        // Not 10.255.255.254: WSL gives that one to its loopback device.
        vec![format!("10.254.253.252:{port}").parse().unwrap()],
        move || {
            let _ = ready.send(());
        },
        async {
            let _ = stopped.await;
        },
    ));
    started.await.unwrap();
    let response = tokio::task::spawn_blocking(move || {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        write!(stream, "GET /healthz HTTP/1.1\r\nHost: {LOOPBACK_HOST}\r\nConnection: close\r\n\r\n").unwrap();
        let mut body = String::new();
        stream.read_to_string(&mut body).unwrap();
        body
    })
    .await
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn phone_master_key_gets_actionable_error_not_a_generic_401() {
    let f = Fixture::new();
    let (status, _, body) = f
        .http(
            true,
            "POST",
            "/auth/pair/consume",
            LAN_HOST,
            Some(LAN_ORIGIN),
            None,
            json!({"code_or_token":f.token,"label":"phone","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["message"], "MASTER_KEY_LOOPBACK_ONLY");
    assert!(!body.to_string().contains(&f.token));
}

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct Running {
    port: u16,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    /// Real listener driven through the LAN ingress router.
    async fn start(f: &Fixture) -> Self {
        Self::start_on(f.server.clone().router_lan()).await
    }

    async fn start_on(router: axum::Router) -> Self {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .unwrap();
        });
        Self { port, stop, task }
    }

    async fn connect(
        &self,
        host: &str,
        origin: Option<&str>,
        cookie: Option<&str>,
        bearer: Option<&str>,
    ) -> Result<Ws, tungstenite::Error> {
        let mut r = format!("ws://127.0.0.1:{}/rpc", self.port).into_client_request().unwrap();
        r.headers_mut().insert("host", host.parse().unwrap());
        r.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
        if let Some(o) = origin {
            r.headers_mut().insert("origin", o.parse().unwrap());
        }
        if let Some(c) = cookie {
            r.headers_mut()
                .insert("cookie", format!("harness_session_{}={c}", host.rsplit(':').next().unwrap()).parse().unwrap());
        }
        if let Some(b) = bearer {
            r.headers_mut().insert("authorization", format!("Bearer {b}").parse().unwrap());
        }
        tokio_tungstenite::connect_async(r).await.map(|(s, _)| s)
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

async fn recv(ws: &mut Ws) -> Value {
    let m = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
    serde_json::from_str(m.to_text().unwrap()).unwrap()
}

async fn call(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    ws.send(Message::text(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())).await.unwrap();
    recv(ws).await
}

async fn initialize(ws: &mut Ws) -> Value {
    call(ws,"init","initialize",json!({"client":{"name":"phone","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":[],"client_instance_id":"phone-test"})).await
}

fn cookie_from(headers: &HeaderMap) -> String {
    let raw = headers["set-cookie"].to_str().unwrap();
    raw.split(';').next().unwrap().strip_prefix(&format!("{COOKIE_NAME}=")).unwrap().to_owned()
}

#[test]
fn lan_allowlist_is_exact_and_cleartext_only_for_private_addresses() {
    let good =
        Allowlist::new(vec![LOOPBACK_HOST.into(), LAN_HOST.into()], vec![LOOPBACK_ORIGIN.into(), LAN_ORIGIN.into()]);
    assert!(good.is_ok());
    // Malformed origins are rejected at configuration time.
    for origin in [
        "http://8.8.8.8:8787",
        "http://198.18.0.1:8787",
        "http://192.168.1.6:8787/",
        "http://192.168.1.6:8787?x=1",
        "http://192.168.1.6:8787#p=x",
        "null",
    ] {
        assert!(Allowlist::new(vec![LAN_HOST.into()], vec![origin.into()]).is_err(), "{origin}");
    }
    let f = Fixture::new();
    // An origin with another port or scheme is well formed, but it does not match exactly.
    assert!(f.server.allowlist.check(&f.headers(LAN_HOST, Some("http://192.168.1.6:9999"))).is_err());
    assert!(f.server.allowlist.check(&f.headers(LAN_HOST, Some("https://192.168.1.6:8787"))).is_err());
    assert!(f.server.allowlist.check(&f.headers(LAN_HOST, Some("http://192.168.1.6"))).is_err());
    // The host must match exactly: an address of the LAN gets in neither by a suffix nor by a wildcard.
    for host in ["192.168.1.6", "192.168.1.6:8788", "evil.192.168.1.6:8787"] {
        assert!(f.server.allowlist.check(&f.headers(host, Some(LAN_ORIGIN))).is_err());
    }
    assert_eq!(f.server.allowlist.check(&f.headers(LAN_HOST, Some(LAN_ORIGIN))).unwrap().as_deref(), Some(LAN_ORIGIN));
}

#[tokio::test]
async fn unpaired_lan_requests_and_master_key_are_rejected() {
    let f = Fixture::new();
    // A page on the LAN without a cookie: 401.
    let (status, _, _) = f.http(false, "GET", "/auth/session", LAN_HOST, Some(LAN_ORIGIN), None, Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // The static page of the LAN entry stays open to everybody; it holds no secret.
    let (status, _, _) = f.http(false, "GET", "/healthz", LAN_HOST, Some(LAN_ORIGIN), None, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    // The LAN entry gives no device for the master key.
    for origin in [Some(LAN_ORIGIN), Some(LOOPBACK_ORIGIN)] {
        let (status, _, _) = f
            .http(
                true,
                "POST",
                "/auth/pair/consume",
                LAN_HOST,
                origin,
                None,
                json!({"code_or_token":f.token,"label":"phone","client_kind":"web"}),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "origin={origin:?}");
    }
    // A native client without an Origin gets nothing for the master key either.
    let (status, _, _) = f
        .http(
            true,
            "POST",
            "/auth/pair/consume",
            LAN_HOST,
            None,
            None,
            json!({"code_or_token":f.token,"label":"native","client_kind":"native"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // At the loopback entry, with a loopback Origin, the master key works as before.
    let (status, headers, _) = f
        .http(
            false,
            "POST",
            "/auth/pair/consume",
            LOOPBACK_HOST,
            Some(LOOPBACK_ORIGIN),
            None,
            json!({"code_or_token":f.token,"label":"desktop","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.contains_key("set-cookie"));

    // A WebSocket without pairing is refused at once.
    let random_token = "00".repeat(32);
    let running = Running::start(&f).await;
    for (origin, cookie, bearer) in [
        (Some(LAN_ORIGIN), None, None),
        (Some(LAN_ORIGIN), Some(random_token.as_str()), None),
        (None, None, Some(random_token.as_str())),
        (Some(LOOPBACK_ORIGIN), None, None),
    ] {
        let err = running
            .connect(LAN_HOST, origin, cookie, bearer)
            .await
            .expect_err("unpaired LAN websocket must be rejected");
        match err {
            tungstenite::Error::Http(resp) => {
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{origin:?}")
            }
            other => panic!("unexpected handshake failure: {other:?}"),
        }
    }
    running.stop().await;
}

#[tokio::test]
async fn master_key_is_rejected_by_lan_business_endpoints() {
    let f = Fixture::new();
    let now = auth::now_ms();
    let code = f.pair(vec![DeviceScope::Read, DeviceScope::Send], 60, now);
    let (status, _, grant) = f
        .http(
            true,
            "POST",
            "/auth/pair/consume",
            LAN_HOST,
            None,
            None,
            json!({"code_or_token":code,"label":"native","client_kind":"native"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let paired_token = grant["token"].as_str().unwrap();
    let invalid_token = "00".repeat(32);

    let lan = Running::start(&f).await;
    let loopback = Running::start_on(f.server.clone().router()).await;
    for (running, host, token, id) in [
        (&loopback, LOOPBACK_HOST, f.token.as_str(), auth::LOCAL_ADMIN_ID),
        (&lan, LAN_HOST, paired_token, grant["device_id"].as_str().unwrap()),
    ] {
        let mut ws = running.connect(host, None, None, Some(token)).await.unwrap();
        assert_eq!(initialize(&mut ws).await["result"]["device"]["id"], id);
    }
    let mut rejection_bodies = Vec::new();
    for token in [&f.token, &invalid_token] {
        // A loopback Host header does not change the listener classification.
        match lan.connect(LOOPBACK_HOST, None, None, Some(token)).await {
            Err(tungstenite::Error::Http(resp)) => {
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
                rejection_bodies.push(resp.into_body());
            }
            Err(other) => panic!("unexpected handshake failure: {other:?}"),
            Ok(_) => panic!("LAN accepted a token that should be rejected"),
        }
    }
    assert_eq!(rejection_bodies[0], rejection_bodies[1]);
    lan.stop().await;
    loopback.stop().await;

    f.server.auth.store.create_workspace(WorkspaceId::new("w"), "/tmp/w", "/tmp/w", now).unwrap();
    f.server.auth.store.write_with(move |tx, _| {
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES('s','session',0)", [])?;
        tx.execute("INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms) VALUES('s','w','test','med','med','test','m','{}','{}','{}','idle',?1,?1)", [now])?;
        Ok(())
    }).unwrap();
    let attachment = |lan: bool, method: &str, path: &str, token: &str| {
        let router = if lan { f.server.clone().router_lan() } else { f.server.clone().router() };
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", if lan { LAN_HOST } else { LOOPBACK_HOST })
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "text/plain")
            .body(if method == "POST" { Body::from("hello") } else { Body::empty() })
            .unwrap();
        async move {
            let res = router.oneshot(request).await.unwrap();
            let status = res.status();
            (status, res.into_body().collect().await.unwrap().to_bytes())
        }
    };
    let upload = "/api/sessions/s/attachments/upload/note.txt";
    let (status, data) = attachment(false, "POST", upload, &f.token).await;
    assert_eq!(status, StatusCode::OK);
    let uploaded: Value = serde_json::from_slice(&data).unwrap();
    let download = uploaded["url"].as_str().unwrap();
    assert_eq!(attachment(true, "POST", upload, paired_token).await.0, StatusCode::OK);
    for (lan, token) in [(false, f.token.as_str()), (true, paired_token)] {
        let (status, data) = attachment(lan, "GET", download, token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&data[..], b"hello");
    }
    for (method, path) in [("POST", upload), ("GET", download)] {
        let master = attachment(true, method, path, &f.token).await;
        assert_eq!(master.0, StatusCode::UNAUTHORIZED);
        assert_eq!(master, attachment(true, method, path, &invalid_token).await);
    }
    for path in [download, "/auth/session"] {
        let request = Request::builder()
            .uri(path)
            .header("host", LAN_HOST)
            .header("sec-fetch-site", "same-origin")
            .header("cookie", format!("{COOKIE_NAME}={}", f.token))
            .body(Body::empty())
            .unwrap();
        let res = f.server.clone().router_lan().oneshot(request).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn lan_pair_code_is_short_one_shot_expiring_and_cookie_is_http_only() {
    let f = Fixture::new();
    let now = auth::now_ms();
    let (code, expires) =
        f.server.auth.create_pair(&f.admin, vec![DeviceScope::Read, DeviceScope::Send], 60, now, None).unwrap();
    assert_eq!(code.len(), 9, "XXXX-XXXX: {code}");
    assert_eq!(expires, now + 60_000);
    assert!(auth::format_pair_code(&code) == code);
    // The phone may send the code with separators and in lower case.
    let typed = format!(" {}", code.replace('-', "").to_ascii_lowercase());
    let (status, headers, body) = f
        .http(
            true,
            "POST",
            "/auth/pair/consume",
            LAN_HOST,
            Some(LAN_ORIGIN),
            None,
            json!({"code_or_token":typed.trim(),"label":"iPhone","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["scopes"], json!(["read", "send"]));
    assert!(body.get("token").is_none(), "browser never sees the token");
    let raw = headers["set-cookie"].to_str().unwrap().to_owned();
    assert!(raw.contains("HttpOnly"));
    assert!(raw.contains("SameSite=Strict"));
    assert!(!raw.contains("Secure"), "LAN is cleartext http: {raw}");
    let cookie = cookie_from(&headers);
    let (status, _, body) =
        f.http(false, "GET", "/auth/session", LAN_HOST, Some(LAN_ORIGIN), Some(&cookie), Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["scopes"], json!(["read", "send"]));
    // It works once: the same code fails the second time.
    let (status, _, _) = f
        .http(
            true,
            "POST",
            "/auth/pair/consume",
            LAN_HOST,
            Some(LAN_ORIGIN),
            None,
            json!({"code_or_token":code,"label":"second","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // An expired code fails.
    let code = f.pair(vec![DeviceScope::Read], 1, now);
    assert_eq!(
        f.server.auth.consume(&code, "late", "web", PairSource::Lan, now + 1_000).err().map(|e| e.code),
        Some(-32001)
    );
    // A malformed code is INVALID_PARAMS and is never looked up.
    for bad in ["", "abc", "123456789", "UUUUUUUU", "abcdefgh-1234"] {
        assert_eq!(
            f.server.auth.consume(bad, "bad", "web", PairSource::Lan, now).err().map(|e| e.code),
            Some(-32602),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn paired_lan_device_gets_ws_and_revocation_cuts_it_immediately() {
    let f = Fixture::new();
    let now = auth::now_ms();
    let (code, _) = f
        .server
        .auth
        .create_pair(&f.admin, vec![DeviceScope::Read, DeviceScope::Send, DeviceScope::Approve], 120, now, None)
        .unwrap();
    let (status, headers, body) = f
        .http(
            true,
            "POST",
            "/auth/pair/consume",
            LAN_HOST,
            Some(LAN_ORIGIN),
            None,
            json!({"code_or_token":code,"label":"phone","client_kind":"web"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = cookie_from(&headers);
    let device_id = body["device_id"].as_str().unwrap().to_owned();
    let scopes = body["scopes"].clone();

    let running = Running::start(&f).await;
    let mut ws = running.connect(LAN_HOST, Some(LAN_ORIGIN), Some(&cookie), None).await.unwrap();
    let init = initialize(&mut ws).await;
    assert_eq!(init["result"]["device"]["id"], json!(device_id));
    assert_eq!(init["result"]["device"]["scopes"], scopes);
    // A paired device may subscribe.
    let sub =
        call(&mut ws, "sub", "event.subscribe", json!({"session_ids":["s-a"],"include_global":true,"mode":"baseline"}))
            .await;
    assert_eq!(sub["result"]["mode"], json!("baseline"));

    // When the computer revokes it, the connection closes at once with 4401.
    f.server.auth.revoke(&f.admin, &device_id, auth::now_ms(), None).unwrap();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
        if let Message::Close(Some(frame)) = m {
            assert_eq!(u16::from(frame.code), CLOSE_UNAUTHENTICATED);
            break;
        }
    }
    // After that the cookie and a new connection are refused.
    let (status, _, _) =
        f.http(false, "GET", "/auth/session", LAN_HOST, Some(LAN_ORIGIN), Some(&cookie), Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let err = running
        .connect(LAN_HOST, Some(LAN_ORIGIN), Some(&cookie), None)
        .await
        .expect_err("revoked device cannot reconnect");
    match err {
        tungstenite::Error::Http(resp) => assert_eq!(resp.status(), StatusCode::UNAUTHORIZED),
        other => panic!("unexpected handshake failure: {other:?}"),
    }
    running.stop().await;
}

#[tokio::test]
async fn lan_host_and_origin_entries_are_exact_and_not_interchangeable() {
    let f = Fixture::new();
    // An origin that is not on the list, or has another scheme or port, gets 403.
    for (host, origin) in [
        (LAN_HOST, Some("http://192.168.1.7:8787")),
        (LAN_HOST, Some("https://192.168.1.6:8787")),
        (LAN_HOST, Some("http://192.168.1.6:8788")),
        (LAN_HOST, Some("http://192.168.1.6:8787/")),
        ("192.168.1.6:8788", Some(LAN_ORIGIN)),
        ("192.168.1.6", Some(LAN_ORIGIN)),
        ("evil.192.168.1.6:8787", Some(LAN_ORIGIN)),
    ] {
        let (status, _, _) = f.http(false, "GET", "/auth/session", host, origin, None, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{host} {origin:?}");
    }
    // Each of the two lists matches exactly and for itself. Mixing them makes nobody an administrator (fixture: see the
    // case above).
    assert!(f.server.allowlist.check(&f.headers(LAN_HOST, Some(LOOPBACK_ORIGIN))).is_ok());
    assert!(f.server.allowlist.check(&f.headers(LOOPBACK_HOST, Some(LAN_ORIGIN))).is_ok());
}

#[tokio::test]
async fn lan_short_code_flood_does_not_rate_limit_loopback_native_pairing() {
    let f = Fixture::new();
    let junk = |kind: &str| json!({"code_or_token":"ZZZZ-ZZZZ","label":"junk","client_kind":kind});
    for _ in 0..12 {
        let (status, _, body) =
            f.http(true, "POST", "/auth/pair/consume", LAN_HOST, Some(LAN_ORIGIN), None, junk("web")).await;
        assert_eq!(body["error"]["message"], "UNAUTHENTICATED", "{status} {body}");
    }
    let (_, _, body) = f.http(true, "POST", "/auth/pair/consume", LAN_HOST, Some(LAN_ORIGIN), None, junk("web")).await;
    assert_eq!(body["error"]["message"], "PAIR_CODE_RATE_LIMITED", "{body}");
    // Origin-less native pairing on loopback keeps the local budget.
    let (status, _, body) =
        f.http(false, "POST", "/auth/pair/consume", LOOPBACK_HOST, None, None, junk("native")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["message"], "UNAUTHENTICATED", "{body}");
}
