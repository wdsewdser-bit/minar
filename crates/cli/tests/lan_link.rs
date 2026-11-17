//! W16a 真实链路：真实 serve + 局域网 IP 配对、续传零重复与撤销 / Real LAN chain: real serve, pair over the LAN IP, resume and revoke.
//!
//! 运行 / Run: cargo test -p harness-cli --test lan_link -- --ignored --nocapture

use futures_util::{SinkExt, StreamExt};
use harness_server::lan;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio_tungstenite::{
    tungstenite::{self, client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn command(id: &str) -> Value {
    json!({"id": id, "created_at_ms": now_ms()})
}

fn web_dist() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("web")
        .join("dist")
}

fn http_blocking(
    addr: (Ipv4Addr, u16),
    method: &str,
    path: &str,
    host: &str,
    origin: Option<&str>,
    cookie: Option<&str>,
    body: &str,
) -> (u16, Vec<(String, String)>, String) {
    let mut stream = TcpStream::connect(addr).expect("connect LAN listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(o) = origin {
        request.push_str(&format!("Origin: {o}\r\n"));
    }
    if let Some(c) = cookie {
        request.push_str(&format!("Cookie: harness_session_{}={c}\r\n", host.rsplit(':').next().unwrap()));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    (status, headers, body.to_owned())
}

async fn http(
    addr: (Ipv4Addr, u16),
    method: &str,
    path: &str,
    host: String,
    origin: Option<String>,
    cookie: Option<String>,
    body: String,
) -> (u16, Vec<(String, String)>, String) {
    let method = method.to_owned();
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        http_blocking(
            addr,
            &method,
            &path,
            &host,
            origin.as_deref(),
            cookie.as_deref(),
            &body,
        )
    })
    .await
    .unwrap()
}

async fn recv(ws: &mut Ws) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .expect("websocket timed out")
        .expect("websocket closed")
        .expect("websocket error");
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

async fn call(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string(),
    ))
    .await
    .unwrap();
    recv(ws).await
}

/// 读帧直到拿到指定 id 的响应（订阅期间可能有 watermark 等通知穿插）。
/// Read frames until the response with this id, skipping interleaved notifications.
async fn call_expect(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    ws.send(Message::text(
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string(),
    ))
    .await
    .unwrap();
    loop {
        let frame = recv(ws).await;
        if frame["id"] == json!(id) {
            return frame;
        }
    }
}

async fn initialize(ws: &mut Ws, name: &str) -> Value {
    call(
        ws,
        "init",
        "initialize",
        json!({"client":{"name":name,"version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":[],"client_instance_id":name}),
    )
    .await
}

async fn connect(
    ip: Ipv4Addr,
    port: u16,
    origin: Option<&str>,
    cookie: Option<&str>,
    bearer: Option<&str>,
) -> std::result::Result<Ws, tungstenite::Error> {
    let mut request = format!("ws://{ip}:{port}/rpc")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    if let Some(o) = origin {
        request
            .headers_mut()
            .insert("origin", o.parse().unwrap());
    }
    if let Some(c) = cookie {
        request
            .headers_mut()
            .insert("cookie", format!("harness_session_{port}={c}").parse().unwrap());
    }
    if let Some(b) = bearer {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {b}").parse().unwrap());
    }
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(socket, _)| socket)
}

/// 收集到 subscription.synced 为止的所有帧 / Collect frames until subscription.synced.
async fn collect_until_synced(ws: &mut Ws) -> Vec<Value> {
    let mut frames = Vec::new();
    loop {
        let frame = recv(ws).await;
        let method = frame["method"].as_str().unwrap_or("").to_owned();
        frames.push(frame);
        if method == "subscription.synced" {
            return frames;
        }
        assert!(frames.len() < 256, "subscription never synced");
    }
}

fn events(frames: &[Value]) -> Vec<Value> {
    frames
        .iter()
        .filter(|f| f["method"] == "event")
        .map(|f| f["params"].clone())
        .collect()
}

fn event_gseq(event: &Value) -> u64 {
    event["gseq"].as_str().unwrap().parse().unwrap()
}

fn synced_gseq(frames: &[Value]) -> (String, String, u64) {
    let synced = frames
        .iter()
        .find(|f| f["method"] == "subscription.synced")
        .expect("synced frame");
    (
        synced["params"]["subscription_key"].as_str().unwrap().to_owned(),
        synced["params"]["log_epoch"].as_str().unwrap().to_owned(),
        synced["params"]["gseq"].as_str().unwrap().parse().unwrap(),
    )
}

async fn wait_listening(ip: Ipv4Addr, port: u16, child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if TcpStream::connect((ip, port)).is_ok() {
            return;
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "harness serve exited before listening"
        );
        assert!(Instant::now() < deadline, "LAN listener never came up");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 独立端口，不触碰用户默认服务 / Isolated port; never touches the user's default service.
#[ignore = "W16c 真实 WG 手机链路 / real WG phone chain"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w16c_cookie_saved_address_browser_and_missing_interface() {
    let ip: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let port = 18788;
    let dir = tempfile::tempdir().unwrap();
    let auth_dir = dir.path().join("auth");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&auth_dir).unwrap();
    let mut cfg = harness_cli::config::AppConfig::default();
    cfg.providers.clear();
    cfg.web_dist = Some(web_dist());
    std::fs::write(auth_dir.join("config.json"), serde_json::to_string(&cfg).unwrap()).unwrap();
    let spawn = |extra: &[&str], log_name: &str| {
        let log = std::fs::File::create(dir.path().join(log_name)).unwrap();
        let mut command = harness_process::command(env!("CARGO_BIN_EXE_harness"));
        command.args(["serve", "--port", &port.to_string(), "--auth-dir"]).arg(&auth_dir)
            .arg("--data-dir").arg(&data_dir).args(extra).stdout(Stdio::null()).stderr(Stdio::from(log));
        ChildGuard(command.spawn().unwrap())
    };
    let mut child = spawn(&["--no-open", "--lan-address", "10.0.0.2", "--save-lan"], "phone.log");
    wait_listening(ip, port, &mut child.0).await;
    let saved = harness_cli::config::AppConfig::load(None, &auth_dir).unwrap();
    assert_eq!(saved.lan.addresses, vec!["10.0.0.2"]);
    assert!(saved.lan.enabled);
    let host = format!("{ip}:{port}");
    let origin = format!("http://{host}");
    let master = std::fs::read_to_string(auth_dir.join("auth.key")).unwrap();
    let log = std::fs::read_to_string(dir.path().join("phone.log")).unwrap();
    assert!(log.contains("Harness LAN entry / 手机入口: http://10.0.0.2:18788"));
    let code = log.lines().find_map(|line| line.split_once("/#p=").map(|(_, code)| code.trim())).expect("startup pairing link printed");
    assert!(!log.contains("#local="));
    let (status, _, body) = http((ip, port), "POST", "/auth/pair/consume", host.clone(), Some(origin.clone()), None,
        json!({"code_or_token":master,"label":"phone","client_kind":"web"}).to_string()).await;
    assert_eq!(status, 401);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["error"]["message"], "MASTER_KEY_LOOPBACK_ONLY");
    let (status, headers, body) = http((ip, port), "POST", "/auth/pair/consume", host.clone(), Some(origin.clone()), None,
        json!({"code_or_token":code,"label":"w16c-phone","client_kind":"web"}).to_string()).await;
    assert_eq!(status, 200);
    let raw_cookie = headers.iter().find(|(k, _)| k == "set-cookie").unwrap().1.clone();
    assert!(raw_cookie.contains("Max-Age=34560000"));
    assert!(raw_cookie.contains("HttpOnly; SameSite=Strict"));
    let cookie = raw_cookie.split(';').next().unwrap().split_once('=').unwrap().1.to_owned();
    let device_id = serde_json::from_str::<Value>(&body).unwrap()["device_id"].as_str().unwrap().to_owned();
    for _ in 0..2 {
        let (status, _, _) = http((ip, port), "GET", "/auth/session", host.clone(), Some(origin.clone()), Some(cookie.clone()), String::new()).await;
        assert_eq!(status, 200);
    }
    let mut phone = connect(ip, port, Some(&origin), Some(&cookie), None).await.unwrap();
    assert!(initialize(&mut phone, "w16c-phone").await.get("result").is_some());
    phone.close(None).await.unwrap();
    drop(phone);
    let mut fresh_phone = connect(ip, port, Some(&origin), Some(&cookie), None).await.unwrap();
    assert!(initialize(&mut fresh_phone, "w16c-phone-reopened").await.get("result").is_some());
    let mut admin = connect(Ipv4Addr::LOCALHOST, port, None, None, Some(&master)).await.unwrap();
    assert!(initialize(&mut admin, "w16c-desktop").await.get("result").is_some());
    let result = call_expect(&mut admin, "revoke", "device.revoke", json!({"device_id":device_id,"command":command("w16c-revoke")})).await;
    assert!(result.get("result").is_some());
    let (status, _, _) = http((ip, port), "GET", "/auth/session", host.clone(), Some(origin.clone()), Some(cookie.clone()), String::new()).await;
    assert_eq!(status, 401);
    assert!(matches!(connect(ip, port, Some(&origin), Some(&cookie), None).await, Err(tungstenite::Error::Http(response)) if response.status().as_u16() == 401));
    drop(fresh_phone);
    drop(admin);
    drop(child);
    eprintln!("[W16c] real CLI 10.0.0.2:18788: startup pairing link printed; master key 401 MASTER_KEY_LOOPBACK_ONLY; phone POST 200; HttpOnly SameSite=Strict Max-Age=34560000; two fresh HTTP + reopened WS authenticated; revoke -> HTTP/WS 401");
    // 不再带 LAN 参数，验证保存地址；真实执行默认浏览器命令 / No LAN arguments: reuse the saved address and execute the browser launcher.
    let mut child = spawn(&[], "browser.log");
    wait_listening(ip, port, &mut child.0).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = std::fs::read_to_string(dir.path().join("browser.log")).unwrap();
        if log.contains("Default browser launch command executed") {
            assert!(!log.contains("#local="));
            break;
        }
        assert!(Instant::now() < deadline, "browser command not executed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(child);
    eprintln!("[W16c] real CLI without LAN override reloaded 10.0.0.2; default browser launch command executed; no login fragment in logs");
    let mut child = spawn(&["--no-open", "--lan-address", "10.255.255.254"], "pending.log");
    wait_listening(Ipv4Addr::LOCALHOST, port, &mut child.0).await;
    let deadline = Instant::now() + Duration::from_secs(14);
    loop {
        let log = std::fs::read_to_string(dir.path().join("pending.log")).unwrap();
        if log.matches("LAN pending").count() >= 2 { break; }
        assert!(Instant::now() < deadline, "LAN retry not observed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (status, _, _) = http((Ipv4Addr::LOCALHOST, port), "GET", "/healthz", format!("127.0.0.1:{port}"), None, None, String::new()).await;
    assert_eq!(status, 200);
    drop(child);
    let path = dir.path().to_owned();
    dir.close().unwrap();
    assert!(!path.exists());
    eprintln!("[W16c] missing 10.255.255.254: two bind attempts at 10s interval; loopback still 200; all owned CLI services stopped and temporary data removed");
}

#[ignore = "真实局域网链路：启动 harness serve --lan 并走本机局域网 IP / real LAN chain"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lan_pair_resume_and_revoke_over_the_real_binary() {
    let lan_ip = lan::primary_lan_address().expect("no private LAN IPv4 on this machine");
    assert!(!lan_ip.is_loopback());
    let port = free_port();
    let dir = tempfile::tempdir().unwrap();
    let auth_dir = dir.path().join("auth");
    let data_dir = dir.path().join("data");
    let host = format!("{lan_ip}:{port}");
    let origin = format!("http://{lan_ip}:{port}");
    let mut child = ChildGuard(
        harness_process::command(env!("CARGO_BIN_EXE_harness"))
            .args(["serve", "--no-open", "--port", &port.to_string()])
            .arg("--auth-dir")
            .arg(&auth_dir)
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("--web-dist")
            .arg(web_dist())
            .args(["--lan-address", &lan_ip.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    wait_listening(lan_ip, port, &mut child.0).await;
    eprintln!("[W16a] harness serve listening on {origin}");

    let master = std::fs::read_to_string(auth_dir.join("auth.key")).unwrap();

    // 1) 未配对的局域网请求：健康检查可匿名，其余一律拒绝
    let (status, _, _) = http(
        (lan_ip, port),
        "GET",
        "/healthz",
        host.clone(),
        Some(origin.clone()),
        None,
        String::new(),
    )
    .await;
    assert_eq!(status, 200);
    let (status, _, _) = http(
        (lan_ip, port),
        "GET",
        "/auth/session",
        host.clone(),
        Some(origin.clone()),
        None,
        String::new(),
    )
    .await;
    assert_eq!(status, 401, "unpaired LAN session must be rejected");
    let (status, _, _) = http(
        (lan_ip, port),
        "POST",
        "/auth/pair/consume",
        host.clone(),
        Some(origin.clone()),
        None,
        json!({"code_or_token":master,"label":"attacker","client_kind":"web"}).to_string(),
    )
    .await;
    assert_eq!(status, 401, "LAN must never accept the master key");
    let unpaired = connect(lan_ip, port, Some(&origin), None, None).await;
    match unpaired {
        Err(tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 401, "unpaired LAN websocket");
        }
        Ok(_) => panic!("unpaired LAN websocket was accepted"),
        Err(other) => panic!("unexpected handshake error: {other:?}"),
    }
    eprintln!("[W16a] unpaired LAN requests rejected (session/consume/ws = 401)");

    // 2) 电脑端（本机管理员）生成一次性短码
    let mut admin = connect(lan_ip, port, None, None, Some(&master)).await.unwrap();
    let init = initialize(&mut admin, "desktop-admin").await;
    assert_eq!(init["result"]["device"]["id"], json!("local-admin"));
    let pair = call(
        &mut admin,
        "pair",
        "device.pair.create",
        json!({"scopes":["read","send","approve"],"ttl_seconds":120,"label":"phone","command":command("pair-1")}),
    )
    .await;
    let code = pair["result"]["code"].as_str().unwrap().to_owned();
    let pair_url = pair["result"]["pair_url"].as_str().unwrap().to_owned();
    assert_eq!(pair_url, format!("{origin}/#p={}", code.replace('-', "")));
    eprintln!("[W16a] pair code {code} qr={pair_url}");

    // 3) 手机用局域网 Origin 消费短码，拿到 HttpOnly Cookie
    let (status, headers, body) = http(
        (lan_ip, port),
        "POST",
        "/auth/pair/consume",
        host.clone(),
        Some(origin.clone()),
        None,
        json!({"code_or_token":code.to_ascii_lowercase(),"label":"phone","client_kind":"web"}).to_string(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let set_cookie = headers
        .iter()
        .find(|(k, _)| k == "set-cookie")
        .map(|(_, v)| v.clone())
        .expect("set-cookie");
    assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
    assert!(!set_cookie.contains("Secure"), "LAN is http: {set_cookie}");
    let phone_token = set_cookie
        .split(';')
        .next()
        .unwrap()
        .split_once('=')
        .unwrap().1
        .to_owned();
    let grant: Value = serde_json::from_str(&body).unwrap();
    let phone_device = grant["device_id"].as_str().unwrap().to_owned();
    assert_eq!(grant["scopes"], json!(["read", "send", "approve"]));
    eprintln!("[W16a] paired device {phone_device} scopes={}", grant["scopes"]);

    // 4) 手机连上并建立基线订阅
    let session = call(
        &mut admin,
        "create",
        "session.create",
        json!({"workspace_id":"default","title":"LAN phone session","baseline_tier":"med","policy_id":"default","command":command("ses-1")}),
    )
    .await;
    let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();

    let mut phone = connect(lan_ip, port, Some(&origin), Some(&phone_token), None)
        .await
        .unwrap();
    let phone_init = initialize(&mut phone, "phone").await;
    assert_eq!(phone_init["result"]["device"]["id"], json!(phone_device));
    let _ = call(
        &mut phone,
        "sub",
        "event.subscribe",
        json!({"session_ids":[session_id],"include_global":true,"mode":"baseline"}),
    )
    .await;
    let baseline = collect_until_synced(&mut phone).await;
    let (subscription_key, log_epoch, synced_at) = synced_gseq(&baseline);
    let baseline_events = events(&baseline).len();
    eprintln!("[W16a] phone baseline synced at gseq {synced_at} ({baseline_events} events)");

    // 5) 在线回合：修改会话，手机应收到该事件
    let (_, _, body) = http(
        (lan_ip, port),
        "GET",
        "/auth/session",
        host.clone(),
        Some(origin.clone()),
        Some(phone_token.clone()),
        String::new(),
    )
    .await;
    assert!(body.contains(&phone_device));
    let through = call(
        &mut admin,
        "events1",
        "session.events",
        json!({"session_id":session_id,"after_seq":"0","limit":50}),
    )
    .await["result"]["through_seq"]
        .as_str()
        .unwrap()
        .to_owned();
    let update1 = call(
        &mut admin,
        "update1",
        "session.update",
        json!({"session_id":session_id,"expected_seq":through,"patch":{"title":"phone-online"},"command":command("upd-1")}),
    )
    .await;
    assert!(update1.get("error").is_none(), "{update1}");
    let first = recv(&mut phone).await;
    assert_eq!(first["method"], json!("event"));
    assert_eq!(first["params"]["type"], json!("session.changed"));
    let last_seen = event_gseq(&first["params"]);
    assert!(last_seen > synced_at);
    eprintln!("[W16a] phone received live event gseq {last_seen}");

    // 6) 断线期间电脑端继续改动，重连用 resume 续传
    let _ = phone.close(None).await;
    drop(phone);
    let through = call(
        &mut admin,
        "events2",
        "session.events",
        json!({"session_id":session_id,"after_seq":"0","limit":50}),
    )
    .await["result"]["through_seq"]
        .as_str()
        .unwrap()
        .to_owned();
    let update2 = call(
        &mut admin,
        "update2",
        "session.update",
        json!({"session_id":session_id,"expected_seq":through,"patch":{"title":"phone-offline"},"command":command("upd-2")}),
    )
    .await;
    assert!(update2.get("error").is_none(), "{update2}");

    let mut phone = connect(lan_ip, port, Some(&origin), Some(&phone_token), None)
        .await
        .unwrap();
    initialize(&mut phone, "phone-resume").await;
    let resume = call(
        &mut phone,
        "resume",
        "event.subscribe",
        json!({"session_ids":[session_id],"include_global":true,"mode":"resume","cursor":{"subscription_key":subscription_key,"log_epoch":log_epoch,"gseq":last_seen.to_string()}}),
    )
    .await;
    assert_eq!(resume["result"]["mode"], json!("resume"), "{resume}");
    let replay = collect_until_synced(&mut phone).await;
    let replayed = events(&replay);
    let gseqs: Vec<u64> = replayed.iter().map(event_gseq).collect();
    assert!(!gseqs.is_empty(), "missed event must be replayed");
    assert!(
        gseqs.iter().all(|g| *g > last_seen),
        "resume replayed already-seen events: {gseqs:?} <= {last_seen}"
    );
    let mut unique = gseqs.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), gseqs.len(), "duplicate events on resume: {gseqs:?}");
    let titles: Vec<String> = replayed
        .iter()
        .filter(|e| e["type"] == json!("session.changed"))
        .map(|e| e["data"]["patch"]["title"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(titles, vec!["phone-offline".to_owned()], "{titles:?}");
    let (_, _, resumed_at) = synced_gseq(&replay);
    assert!(resumed_at > last_seen);
    eprintln!("[W16a] resume from {last_seen} replayed {gseqs:?} without duplicates");

    // 6.5) 手机在线时电脑新建会话：global 的 session.listed 让手机知道并补订阅
    let second = call(
        &mut admin,
        "create2",
        "session.create",
        json!({"workspace_id":"default","title":"created while phone online","baseline_tier":"med","policy_id":"default","command":command("ses-2")}),
    )
    .await;
    let second_id = second["result"]["session_id"].as_str().unwrap().to_owned();
    let mut directory = None;
    for _ in 0..8 {
        let frame = recv(&mut phone).await;
        if frame["method"] == json!("event") && frame["params"]["type"] == json!("session.listed") {
            directory = Some(frame["params"].clone());
            break;
        }
    }
    let directory = directory.expect("phone must receive session.listed on the global stream");
    assert_eq!(directory["stream_id"], json!("global"));
    assert_eq!(directory["data"]["session_id"], json!(second_id));
    let rejoin = call_expect(
        &mut phone,
        "sub2",
        "event.subscribe",
        json!({"session_ids":[session_id, second_id],"include_global":true,"mode":"baseline"}),
    )
    .await;
    assert_eq!(rejoin["result"]["mode"], json!("baseline"), "{rejoin}");
    let joined = collect_until_synced(&mut phone).await;
    let created = joined
        .iter()
        .filter(|frame| frame["method"] == json!("subscription.snapshot"))
        .flat_map(|frame| frame["params"]["timeline"].as_array().cloned().unwrap_or_default())
        .find(|event| {
            event["type"] == json!("session.created")
                && event["data"]["session_id"] == json!(second_id)
        });
    assert!(created.is_some(), "new session baseline must carry session.created");
    eprintln!("[W16a] phone learned {second_id} from session.listed and subscribed to it");

    // 7) 电脑端撤销设备：连接立即断开，重连被拒
    let revoke = call(
        &mut admin,
        "revoke",
        "device.revoke",
        json!({"device_id":phone_device,"command":command("revoke-1")}),
    )
    .await;
    assert!(revoke.get("error").is_none(), "{revoke}");
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), phone.next())
            .await
            .expect("revocation close timed out");
        match message {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), 4401);
                break;
            }
            Some(Ok(_)) => continue,
            other => panic!("unexpected frame before close: {other:?}"),
        }
    }
    match connect(lan_ip, port, Some(&origin), Some(&phone_token), None).await {
        Err(tungstenite::Error::Http(resp)) => assert_eq!(resp.status(), 401),
        Ok(_) => panic!("revoked device reconnected"),
        Err(other) => panic!("unexpected handshake error: {other:?}"),
    }
    // 一次性码不能二次消费
    let (status, _, _) = http(
        (lan_ip, port),
        "POST",
        "/auth/pair/consume",
        host,
        Some(origin.clone()),
        None,
        json!({"code_or_token":code,"label":"again","client_kind":"web"}).to_string(),
    )
    .await;
    assert_eq!(status, 401);
    eprintln!("[W16a] revoked device closed with 4401 and cannot reconnect");
}
