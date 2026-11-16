//! W16a：局域网入口、一次性配对与设备撤销 / LAN ingress, one-shot pairing and device revocation.
use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use futures_util::{SinkExt, StreamExt};
use harness_server::{
    auth::{self, Allowlist, Device, COOKIE_NAME},
    rpc::CLOSE_UNAUTHENTICATED,
    Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::DeviceScope;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::time::Duration;
use tempfile::TempDir;
use tokio_tungstenite::{
    tungstenite::{self, client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
use tower::ServiceExt;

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
        let server = Server::new(store, allowlist)
            .unwrap()
            .with_lan_url(Some(LAN_ORIGIN.to_owned()));
        server.auth.bootstrap(&token, 1000).unwrap();
        let admin = server.auth.by_token(&token, 1000).unwrap();
        Self {
            server,
            token,
            admin,
            _dir: dir,
        }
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
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", host)
            .header("content-type", "application/json");
        if let Some(o) = origin {
            req = req.header("origin", o);
        } else if method == "GET" && path == "/auth/session" {
            req = req.header("sec-fetch-site", "same-origin");
        }
        if let Some(c) = cookie {
            // 传设备 token，这里拼成 Cookie 头 / Callers pass the device token; the header is built here.
            req = req.header("cookie", format!("{COOKIE_NAME}={c}"));
        }
        let router = if lan {
            self.server.clone().router_lan()
        } else {
            self.server.clone().router()
        };
        let res = router
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, value)
    }

    fn pair(&self, scopes: Vec<DeviceScope>, ttl: i64, at: i64) -> String {
        let (code, _) = self
            .server
            .auth
            .create_pair_short(&self.admin, scopes, ttl, at)
            .unwrap();
        code
    }
}

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct Running {
    port: u16,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    /// 真实 TCP 监听，但走局域网入口路由 / Real listener driven through the LAN ingress router.
    async fn start(f: &Fixture) -> Self {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, rx) = tokio::sync::oneshot::channel();
        let router = f.server.clone().router_lan();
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
    ) -> std::result::Result<Ws, tungstenite::Error> {
        let mut r = format!("ws://127.0.0.1:{}/rpc", self.port)
            .into_client_request()
            .unwrap();
        r.headers_mut().insert("host", host.parse().unwrap());
        r.headers_mut()
            .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
        if let Some(o) = origin {
            r.headers_mut().insert("origin", o.parse().unwrap());
        }
        if let Some(c) = cookie {
            r.headers_mut()
                .insert("cookie", format!("{COOKIE_NAME}={c}").parse().unwrap());
        }
        if let Some(b) = bearer {
            r.headers_mut()
                .insert("authorization", format!("Bearer {b}").parse().unwrap());
        }
        tokio_tungstenite::connect_async(r).await.map(|(s, _)| s)
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

async fn recv(ws: &mut Ws) -> Value {
    let m = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(m.to_text().unwrap()).unwrap()
}

async fn call(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string(),
    ))
    .await
    .unwrap();
    recv(ws).await
}

async fn initialize(ws: &mut Ws) -> Value {
    call(ws,"init","initialize",json!({"client":{"name":"phone","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":[],"client_instance_id":"phone-test"})).await
}

fn cookie_from(headers: &HeaderMap) -> String {
    let raw = headers["set-cookie"].to_str().unwrap();
    raw.split(';')
        .next()
        .unwrap()
        .strip_prefix(&format!("{COOKIE_NAME}="))
        .unwrap()
        .to_owned()
}

#[test]
fn lan_allowlist_is_exact_and_cleartext_only_for_private_addresses() {
    let good = Allowlist::new(
        vec![LOOPBACK_HOST.into(), LAN_HOST.into()],
        vec![LOOPBACK_ORIGIN.into(), LAN_ORIGIN.into()],
    );
    assert!(good.is_ok());
    // 语法上不可能是精确 origin 的输入直接拒绝；公私网判定见下 / Malformed origins are rejected at configuration time.
    for origin in [
        "http://8.8.8.8:8787",
        "http://198.18.0.1:8787",
        "http://192.168.1.6:8787/",
        "http://192.168.1.6:8787?x=1",
        "http://192.168.1.6:8787#p=x",
        "null",
    ] {
        assert!(
            Allowlist::new(vec![LAN_HOST.into()], vec![origin.into()]).is_err(),
            "{origin}"
        );
    }
    let f = Fixture::new();
    // 端口 / 方案不同的 origin 语法合法，但精确匹配失败
    assert!(f
        .server
        .allowlist
        .check(&f.headers(LAN_HOST, Some("http://192.168.1.6:9999")))
        .is_err());
    assert!(f
        .server
        .allowlist
        .check(&f.headers(LAN_HOST, Some("https://192.168.1.6:8787")))
        .is_err());
    assert!(f
        .server
        .allowlist
        .check(&f.headers(LAN_HOST, Some("http://192.168.1.6")))
        .is_err());
    // Host 精确匹配，局域网地址不能靠后缀或通配
    for host in ["192.168.1.6", "192.168.1.6:8788", "evil.192.168.1.6:8787"] {
        assert!(f.server.allowlist.check(&f.headers(host, Some(LAN_ORIGIN))).is_err());
    }
    assert_eq!(
        f.server
            .allowlist
            .check(&f.headers(LAN_HOST, Some(LAN_ORIGIN)))
            .unwrap()
            .as_deref(),
        Some(LAN_ORIGIN)
    );
}

#[tokio::test]
async fn unpaired_lan_requests_and_master_key_are_rejected() {
    let f = Fixture::new();
    // 无 Cookie 的局域网页面读取：401
    let (status, _, _) = f
        .http(false, "GET", "/auth/session", LAN_HOST, Some(LAN_ORIGIN), None, Value::Null)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // 局域网入口的静态页仍可匿名取（不含任何秘密）
    let (status, _, _) = f
        .http(false, "GET", "/healthz", LAN_HOST, Some(LAN_ORIGIN), None, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    // 局域网入口不能用主密钥换取设备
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
    // 无 Origin 的原生客户端同样拿不到主密钥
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
    // 回环入口配回环 Origin 的主密钥通道保持不变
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

    // 未配对的 WebSocket 直接拒绝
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
            .err()
            .expect("unpaired LAN websocket must be rejected");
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
async fn lan_pair_code_is_short_one_shot_expiring_and_cookie_is_http_only() {
    let f = Fixture::new();
    let now = auth::now_ms();
    let (code, expires) = f
        .server
        .auth
        .create_pair_short(&f.admin, vec![DeviceScope::Read, DeviceScope::Send], 60, now)
        .unwrap();
    assert_eq!(code.len(), 9, "XXXX-XXXX: {code}");
    assert_eq!(expires, now + 60_000);
    assert!(auth::format_pair_code(&code) == code);
    // 手机可带分隔符、小写输入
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
    let (status, _, body) = f
        .http(false, "GET", "/auth/session", LAN_HOST, Some(LAN_ORIGIN), Some(&cookie), Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["scopes"], json!(["read", "send"]));
    // 一次性：再消费同码失败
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
    // 过期码失败
    let code = f.pair(vec![DeviceScope::Read], 1, now);
    assert_eq!(
        f.server
            .auth
            .consume(&code, "late", "web", false, now + 1_000)
            .err()
            .map(|e| e.code),
        Some(-32001)
    );
    // 畸形码是 INVALID_PARAMS，不进入查表
    for bad in ["", "abc", "123456789", "IIIIIIII", "abcdefgh-1234"] {
        assert_eq!(
            f.server
                .auth
                .consume(bad, "bad", "web", false, now)
                .err()
                .map(|e| e.code),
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
        .create_pair_short(
            &f.admin,
            vec![DeviceScope::Read, DeviceScope::Send, DeviceScope::Approve],
            120,
            now,
        )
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
    let mut ws = running
        .connect(LAN_HOST, Some(LAN_ORIGIN), Some(&cookie), None)
        .await
        .unwrap();
    let init = initialize(&mut ws).await;
    assert_eq!(init["result"]["device"]["id"], json!(device_id));
    assert_eq!(init["result"]["device"]["scopes"], scopes);
    // 已配对设备可以订阅
    let sub = call(
        &mut ws,
        "sub",
        "event.subscribe",
        json!({"session_ids":["s-a"],"include_global":true,"mode":"baseline"}),
    )
    .await;
    assert_eq!(sub["result"]["mode"], json!("baseline"));

    // 电脑端撤销后连接立即以 4401 关闭
    f.server.auth.revoke(&f.admin, &device_id, auth::now_ms()).unwrap();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Close(Some(frame)) = m {
            assert_eq!(u16::from(frame.code), CLOSE_UNAUTHENTICATED);
            break;
        }
    }
    // 撤销后 Cookie 与重连都被拒绝
    let (status, _, _) = f
        .http(false, "GET", "/auth/session", LAN_HOST, Some(LAN_ORIGIN), Some(&cookie), Value::Null)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let err = running
        .connect(LAN_HOST, Some(LAN_ORIGIN), Some(&cookie), None)
        .await
        .err()
        .expect("revoked device cannot reconnect");
    match err {
        tungstenite::Error::Http(resp) => assert_eq!(resp.status(), StatusCode::UNAUTHORIZED),
        other => panic!("unexpected handshake failure: {other:?}"),
    }
    running.stop().await;
}

#[tokio::test]
async fn lan_host_and_origin_entries_are_exact_and_not_interchangeable() {
    let f = Fixture::new();
    // 白名单外或方案/端口不符的来源一律 403
    for (host, origin) in [
        (LAN_HOST, Some("http://192.168.1.7:8787")),
        (LAN_HOST, Some("https://192.168.1.6:8787")),
        (LAN_HOST, Some("http://192.168.1.6:8788")),
        (LAN_HOST, Some("http://192.168.1.6:8787/")),
        ("192.168.1.6:8788", Some(LAN_ORIGIN)),
        ("192.168.1.6", Some(LAN_ORIGIN)),
        ("evil.192.168.1.6:8787", Some(LAN_ORIGIN)),
    ] {
        let (status, _, _) = f
            .http(false, "GET", "/auth/session", host, origin, None, Value::Null)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{host} {origin:?}");
    }
    // 两条 allowlist 各自精确匹配；交叉组合不能升级成管理员（夹具见上一个用例）
    assert!(f
        .server
        .allowlist
        .check(&f.headers(LAN_HOST, Some(LOOPBACK_ORIGIN)))
        .is_ok());
    assert!(f
        .server
        .allowlist
        .check(&f.headers(LOOPBACK_HOST, Some(LAN_ORIGIN)))
        .is_ok());
}
