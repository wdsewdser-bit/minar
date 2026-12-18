//! W14 r1 第 6 项真实验收：serve 退出后 AGY/Claude 桥接子进程不得残留。
//! Real acceptance for W14 r1 item 6: no orphan bridge child processes after serve stops.
//!
//! 运行（需要真实 agy 额度或已登录的 claude CLI）：
//!   cargo test -p harness-cli --test w14_shutdown_repro -- --ignored --nocapture
//!   W14_REPRO_PROVIDER=claude cargo test -p harness-cli --test w14_shutdown_repro -- --ignored --nocapture

#![cfg(windows)]

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::Stdio,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use harness_cli::config::{AppConfig, ProviderConfig};
use harness_types::tiers::ThinkingLevel;
use serde_json::{json, Value};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

type WsConn = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn http_raw(port: u16, method: &str, path: &str, origin: Option<&str>, body: Option<&str>) -> String {
    let mut stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let origin_hdr = origin.map(|o| format!("Origin: {o}\r\n")).unwrap_or_default();
    let req = match body {
        Some(b) => format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{origin_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
            b.len()
        ),
        None => format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{origin_hdr}Connection: close\r\n\r\n"
        ),
    };
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    resp
}

fn pair_web(port: u16, master_token: &str) -> String {
    let origin = format!("http://127.0.0.1:{port}");
    let body = json!({
        "code_or_token": master_token,
        "label": "w14-shutdown-repro",
        "client_kind": "web",
    })
    .to_string();
    let resp = http_raw(port, "POST", "/auth/pair/consume", Some(&origin), Some(&body));
    let headers = resp.split("\r\n\r\n").next().unwrap_or("");
    headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("set-cookie") {
                Some(v.trim().split(';').next()?.to_owned())
            } else {
                None
            }
        })
        .expect("set-cookie header")
}

async fn connect_ws(port: u16, cookie: &str) -> WsConn {
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("ws://127.0.0.1:{port}/rpc");
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("host", format!("127.0.0.1:{port}").parse().unwrap());
    req.headers_mut().insert("origin", origin.parse().unwrap());
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    req.headers_mut()
        .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws
}

fn cmd_env(id: &str) -> Value {
    json!({ "id": id, "created_at_ms": now_ms() })
}

async fn rpc_call(ws: &mut WsConn, id: &str, method: &str, params: Value) -> Value {
    let frame =
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
    ws.send(Message::Text(frame.into())).await.unwrap();
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(20), ws.next())
            .await
            .expect("rpc_call timeout")
            .expect("ws closed")
            .expect("ws err");
        let Message::Text(txt) = msg else { continue };
        let v: Value = serde_json::from_str(&txt).unwrap();
        if v.get("id").and_then(Value::as_str) == Some(id) {
            return v;
        }
    }
}

/// 用 PowerShell 列出全部进程的 (pid, ppid, commandline)。
fn snapshot_processes() -> BTreeMap<u32, (u32, String)> {
    let script = r#"Get-CimInstance Win32_Process | ForEach-Object { "$($_.ProcessId)|$($_.ParentProcessId)|$($_.CommandLine)" }"#;
    let out = harness_process::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .expect("powershell");
    let mut map = BTreeMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.trim().splitn(3, '|');
        let (Some(pid), Some(ppid)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (pid.trim().parse::<u32>(), ppid.trim().parse::<u32>()) else {
            continue;
        };
        let cmd: String = parts.next().unwrap_or("").chars().take(200).collect();
        map.insert(pid, (ppid, cmd));
    }
    map
}

fn descendants(root: u32, procs: &BTreeMap<u32, (u32, String)>) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, (ppid, cmd)) in procs {
            if *ppid == parent && *pid != root {
                out.push((*pid, cmd.clone()));
                frontier.push(*pid);
            }
        }
    }
    out
}

fn is_alive(pid: u32) -> bool {
    let script = format!(
        "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"
    );
    harness_process::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires live agy/claude CLI, network quota and a real serve process"]
async fn serve_shutdown_leaves_no_orphan_bridge_processes() {
    let provider = std::env::var("W14_REPRO_PROVIDER").unwrap_or_else(|_| "agy".to_owned());
    let (provider_id, kind, model, base_url) = if provider == "claude" {
        ("claude-bridge", "claude-bridge", "haiku", "cli://claude")
    } else {
        ("agy", "agy", "gemini-4-hydrogen-low", "cli://agy")
    };

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let auth_dir = root.join("auth");
    let data_dir = root.join("data");
    let cfg_path = root.join("config.json");
    std::fs::create_dir_all(&auth_dir).unwrap();

    let mut cfg = AppConfig::default();
    cfg.providers = vec![ProviderConfig {
        id: provider_id.to_owned(),
        kind: kind.to_owned(),
        base_url: base_url.to_owned(),
        api_key_env: String::new(),
        models: vec![model.to_owned()], ..Default::default()
    }];
    for tier in [
        &mut cfg.tiers.low,
        &mut cfg.tiers.med,
        &mut cfg.tiers.high,
        &mut cfg.tiers.xhigh,
    ] {
        tier.primary.provider_id = provider_id.to_owned();
        tier.primary.model_id = model.to_owned();
        tier.primary.default_thinking = ThinkingLevel::Low;
    }
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let log_path = root.join("serve.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut serve = harness_process::command(env!("CARGO_BIN_EXE_harness"))
        .arg("serve")
        .arg("--no-open")
        .args(["--port", &port.to_string()])
        .arg("--auth-dir")
        .arg(&auth_dir)
        .arg("--data-dir")
        .arg(&data_dir)
        .arg("--config")
        .arg(&cfg_path)
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn harness serve");
    let serve_pid = serve.id();
    println!("[REPRO] serve pid={serve_pid} port={port} provider={provider_id}");

    let log_text = || std::fs::read_to_string(&log_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_err() {
        assert!(
            Instant::now() < deadline,
            "serve did not start; log:\n{}",
            log_text()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let auth_file = auth_dir.join("auth.key");
    while !auth_file.is_file() {
        assert!(Instant::now() < deadline, "auth key not created");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let master = harness_server::auth::load_or_create_key(&auth_dir).unwrap();

    let cookie = pair_web(port, &master);
    let mut ws = connect_ws(port, &cookie).await;
    let init = rpc_call(
        &mut ws,
        "init-1",
        "initialize",
        json!({
            "client": {"name": "w14-shutdown-repro", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "w14-shutdown-repro-1",
        }),
    )
    .await;
    assert!(init["error"].is_null(), "initialize failed: {init}");

    let created = rpc_call(
        &mut ws,
        "sc-1",
        "session.create",
        json!({
            "workspace_id": "w14-shutdown-repro",
            "title": "W14 shutdown repro",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env("cmd-sc-1"),
        }),
    )
    .await;
    assert!(created["error"].is_null(), "session.create failed: {created}");
    let session_id = created["result"]["session_id"].as_str().unwrap().to_owned();
    println!("[REPRO] session_id={session_id}");
    let _ = rpc_call(
        &mut ws,
        "sub-1",
        "event.subscribe",
        json!({"session_ids": [session_id], "include_global": false, "mode": "baseline"}),
    )
    .await;

    let prompt = "Use call_mcp_tool with ServerName \"harness\" and ToolName \"bash\" exactly once: Arguments {\"cmd\": \"ping -n 90 127.0.0.1\", \"rationale\": \"long running command to verify shutdown process cleanup\"}. Then reply done.";
    let sent = rpc_call(
        &mut ws,
        "t1",
        "turn.send",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": prompt}],
            "delivery": "queue",
            "skip_prefetch": true,
            "command": cmd_env("cmd-t1"),
        }),
    )
    .await;
    assert!(sent["error"].is_null(), "turn.send failed: {sent}");

    // 等待桥接子进程真正起来（agy/claude + 其 MCP node 子进程），并回复权限请求。
    let mut tracked: Vec<(u32, String)> = Vec::new();
    let mut permission_seq = 0usize;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut last_len = 0usize;
    while Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Text(txt)))) =
            tokio::time::timeout(Duration::from_millis(200), ws.next()).await
        {
            let v: Value = serde_json::from_str(&txt).unwrap();
            if v.get("method").and_then(Value::as_str) == Some("event") {
                let params = v.get("params").cloned().unwrap_or(Value::Null);
                let kind = params.get("type").and_then(Value::as_str).unwrap_or("");
                if kind == "permission.requested" {
                    let pid = params
                        .get("data")
                        .and_then(|d| d.get("permission_id"))
                        .or_else(|| params.get("permission_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    permission_seq += 1;
                    println!("[REPRO] permission.requested id={pid}");
                    let reply = rpc_call(
                        &mut ws,
                        &format!("pr-{permission_seq}"),
                        "permission.reply",
                        json!({
                            "permission_id": pid,
                            "decision": "always",
                            "command": cmd_env(&format!("cmd-pr-{permission_seq}")),
                        }),
                    )
                    .await;
                    assert!(reply["error"].is_null(), "permission.reply failed: {reply}");
                }
            }
        }
        let procs = snapshot_processes();
        let desc = descendants(serve_pid, &procs);
        if desc.len() != last_len {
            println!("[REPRO] live descendants: {desc:?}");
            last_len = desc.len();
        }
        if desc.len() >= 2 {
            println!("[REPRO] bridge process tree ready: {desc:?}");
            tokio::time::sleep(Duration::from_secs(2)).await;
            tracked = descendants(serve_pid, &snapshot_processes());
            break;
        }
    }
    assert!(
        !tracked.is_empty(),
        "no bridge child process observed before shutdown; serve log:\n{}",
        log_text()
    );
    println!("[REPRO] tracking {} bridge descendant(s):", tracked.len());
    for (pid, cmd) in &tracked {
        println!("[REPRO]   pid={pid} cmd={cmd}");
    }

    // 只强杀 serve 本身（不带 /T）：桥接子进程必须由 Job Object 兜底清理，而不是靠 taskkill /T。
    let killed = harness_process::command("taskkill")
        .args(["/PID", &serve_pid.to_string(), "/F"])
        .status()
        .expect("taskkill");
    println!("[REPRO] taskkill /F serve pid={serve_pid} status={killed}");
    let _ = serve.wait();
    println!("[REPRO] serve exited");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let alive: Vec<u32> = tracked
            .iter()
            .map(|(pid, _)| *pid)
            .filter(|pid| is_alive(*pid))
            .collect();
        if alive.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "orphan bridge processes survived serve exit: {alive:?}; tracked={tracked:?}; log:\n{}",
            log_text()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!(
        "[REPRO] PASS: all {} tracked descendant process(es) are gone after serve exit",
        tracked.len()
    );
}
