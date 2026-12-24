//! W16c 手工真实链路验收，只使用临时数据 / Manual live acceptance, temporary data only.
use harness_server::{
    auth::{self, Allowlist},
    Server,
};
use harness_store::{Store, StoreConfig};
use serde_json::json;
use std::{io::Write, net::Ipv4Addr, process::Stdio, time::Duration};

fn curl(origin: &str, path: &str, body: &str, cookie: Option<&str>, request_origin: &str) -> String {
    let mut command = harness_process::command(if cfg!(windows) { "curl.exe" } else { "curl" });
    command.args([
        "--noproxy",
        "*",
        "--silent",
        "--show-error",
        "--max-time",
        "5",
        "--include",
        "--header",
        &format!("Origin: {request_origin}"),
        "--header",
        "Content-Type: application/json",
    ]);
    if let Some(cookie) = cookie {
        command.args(["--header", &format!("Cookie: {cookie}")]);
    }
    if !body.is_empty() {
        command.args(["--data-binary", "@-"]);
    }
    let mut child = command
        .arg(format!("{origin}{path}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "curl transport failed (secrets omitted)");
    String::from_utf8(output.stdout).unwrap()
}

#[ignore = "真实 WG 地址与 curl 验收 / real WG address and curl acceptance"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w16c_local_link_curl_and_late_lan_binding() {
    let port = 18790;
    let ip: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let local = format!("http://127.0.0.1:{port}");
    let remote = format!("http://{ip}:{port}");
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(dir.path().join("data"))).unwrap();
    let server = Server::new(
        store,
        Allowlist::new(vec![format!("127.0.0.1:{port}"), format!("{ip}:{port}")], vec![local.clone(), remote.clone()])
            .unwrap(),
    )
    .unwrap();
    server.auth.bootstrap(&auth::random_secret().unwrap(), auth::now_ms()).unwrap();
    let token = server.auth.issue_local_login(auth::now_ms()).unwrap();
    let auth = server.auth.clone();
    // 占住 LAN 端口模拟暂不可绑定，回环仍须可用 / Occupy LAN to simulate delayed binding while loopback remains usable.
    let occupied = std::net::TcpListener::bind((ip, port)).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let (ready, started) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.serve_lan_ready(
        port,
        vec![(ip, port).into()],
        move || {
            let _ = ready.send(());
        },
        async {
            let _ = stopped.await;
        },
    ));
    if started.await.is_err() {
        panic!("isolated listener failed: {:?}", task.await);
    }
    let health = curl(&local, "/healthz", "", None, &local);
    assert!(health.starts_with("HTTP/1.1 200"));
    eprintln!("[W16c] loopback 18790 healthy while LAN bind unavailable");
    let response = curl(&local, "/auth/local/consume", &json!({"token":token}).to_string(), None, &local);
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains("Max-Age=34560000"));
    let cookie = response
        .lines()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(key, _)| key.eq_ignore_ascii_case("set-cookie"))
                .map(|(_, value)| value.trim().split(';').next().unwrap().to_owned())
        })
        .unwrap();
    let session = curl(&local, "/auth/session", "", Some(&cookie), &local);
    assert!(session.starts_with("HTTP/1.1 200") && session.contains("manage"));
    let repeat = curl(&local, "/auth/local/consume", &json!({"token":token}).to_string(), None, &local);
    assert!(repeat.starts_with("HTTP/1.1 401"));
    eprintln!("[W16c] curl POST local fragment exchange: 200, administrator cookie, Max-Age=34560000; replay: 401");
    let expired = auth.issue_local_login(auth::now_ms() - 60_000).unwrap();
    assert!(curl(&local, "/auth/local/consume", &json!({"token":expired}).to_string(), None, &local)
        .starts_with("HTTP/1.1 401"));
    drop(occupied);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if tokio::net::TcpStream::connect((ip, port)).await.is_ok() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(curl(&remote, "/healthz", "", None, &remote).starts_with("HTTP/1.1 200"));
    let token = auth.issue_local_login(auth::now_ms()).unwrap();
    assert!(curl(&remote, "/auth/local/consume", &json!({"token":token}).to_string(), None, &local)
        .starts_with("HTTP/1.1 401"));
    assert!(curl(&local, "/auth/local/consume", &json!({"token":token}).to_string(), None, &local)
        .starts_with("HTTP/1.1 200"));
    eprintln!("[W16c] LAN 10.0.0.2:18790 bound after retry; expired token: 401; LAN exchange with spoofed loopback Origin: 401, same token still works on real loopback");
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    drop(auth);
    let path = dir.path().to_owned();
    dir.close().unwrap();
    assert!(!path.exists());
    eprintln!("[W16c] live library listener stopped and temporary data removed");
}
