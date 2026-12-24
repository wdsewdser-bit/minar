//! 真实链路验收测试（W14）：真实 `harness serve` + 真实 `agy` CLI (`gemini-4-hydrogen-low`) + 共享 MCP 工具层。
//!
//! 运行方式：
//!   cargo test -p harness-cli --test agy_live -- --ignored --nocapture

#[path = "support/free_port.rs"]
mod free_port;

use free_port::free_port;
use std::{
    collections::HashSet,
    io::{Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use harness_cli::config::{AppConfig, ProviderConfig};
use harness_providers::{
    agy_bridge::{default_agents_dir, default_mcp_config_path},
    AgyBridge,
};
use harness_server::{
    auth::{load_or_create_key, now_ms, Allowlist},
    runtime_bridge::RuntimeService,
    Server,
};
use harness_store::{Store, StoreConfig};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

type WsConn = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct GeminiCleanupGuard {
    agents_dir: Option<PathBuf>,
    preexisting_agents: HashSet<String>,
    mcp_config_path: Option<PathBuf>,
    prev_mcp_config: Option<Vec<u8>>,
    outside_path: PathBuf,
    agy: Arc<AgyBridge>,
    session_id: Option<String>,
}

impl GeminiCleanupGuard {
    fn capture(agy: Arc<AgyBridge>, outside_path: PathBuf) -> Self {
        let agents_dir = default_agents_dir();
        let mut preexisting_agents = HashSet::new();
        if let Some(dir) = agents_dir.as_deref() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        preexisting_agents.insert(name.to_owned());
                    }
                }
            }
        }
        let mcp_config_path = default_mcp_config_path();
        let prev_mcp_config = mcp_config_path.as_deref().and_then(|p| std::fs::read(p).ok());
        Self { agents_dir, preexisting_agents, mcp_config_path, prev_mcp_config, outside_path, agy, session_id: None }
    }
}

impl Drop for GeminiCleanupGuard {
    fn drop(&mut self) {
        if let Some(sid) = self.session_id.take() {
            self.agy.close_session(&sid);
        }
        if let Some(dir) = self.agents_dir.as_deref() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with("harness-") && !self.preexisting_agents.contains(&name) && p.is_dir() {
                        let _ = std::fs::remove_dir_all(&p);
                    }
                }
            }
        }
        if let Some(mcp_path) = self.mcp_config_path.as_deref() {
            match &self.prev_mcp_config {
                Some(bytes) => {
                    let _ = std::fs::write(mcp_path, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(mcp_path);
                }
            }
        }
        let _ = std::fs::remove_file(&self.outside_path);
    }
}

fn http_raw(port: u16, method: &str, path: &str, origin: Option<&str>, body: Option<&str>) -> String {
    let mut stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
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
    stream.read_to_string(&mut resp).unwrap();
    resp
}

fn pair_web(port: u16, master_token: &str) -> String {
    let origin = format!("http://127.0.0.1:{port}");
    let body = json!({
        "code_or_token": master_token,
        "label": "agy-live-test",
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
    req.headers_mut().insert("host", format!("127.0.0.1:{port}").parse().unwrap());
    req.headers_mut().insert("origin", origin.parse().unwrap());
    req.headers_mut().insert("cookie", cookie.parse().unwrap());
    req.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws
}

fn cmd_env(id: &str) -> Value {
    json!({ "id": id, "created_at_ms": now_ms() })
}

async fn rpc_call(ws: &mut WsConn, id: &str, method: &str, params: Value) -> (Value, Vec<Value>) {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string();
    ws.send(Message::Text(frame.into())).await.unwrap();
    let mut notifs = Vec::new();
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(15), ws.next())
            .await
            .expect("rpc_call timeout")
            .expect("ws closed")
            .expect("ws err");
        let Message::Text(txt) = msg else {
            continue;
        };
        let v: Value = serde_json::from_str(&txt).unwrap();
        if v.get("id").and_then(Value::as_str) == Some(id) {
            return (v, notifs);
        }
        notifs.push(v);
    }
}

fn extract_event_records(frame: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    match frame.get("method").and_then(Value::as_str) {
        Some("event") => {
            if let Some(p) = frame.get("params") {
                let kind = p.get("type").and_then(Value::as_str).unwrap_or("").to_owned();
                let data = p.get("data").cloned().unwrap_or_else(|| p.clone());
                out.push((kind, data));
            }
        }
        Some("event.batch") => {
            if let Some(events) =
                frame.get("params").and_then(|p| p.get("events").or_else(|| p.get("items"))).and_then(Value::as_array)
            {
                for ev in events {
                    let kind = ev.get("type").and_then(Value::as_str).unwrap_or("").to_owned();
                    let data = ev.get("data").or_else(|| ev.get("payload")).cloned().unwrap_or_else(|| ev.clone());
                    out.push((kind, data));
                }
            }
        }
        _ => {}
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires live agy CLI and network quota"]
async fn agy_live_mcp_permission_sandbox_steer_and_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let auth_dir = root.join("auth");
    let data_dir = root.join("data");
    let outside_file = std::env::temp_dir().join(format!("harness_agy_outside_{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&outside_file);

    let port = free_port();
    let host = format!("127.0.0.1:{port}");
    let origin = format!("http://127.0.0.1:{port}");

    let mut cfg = AppConfig::default();
    cfg.providers = vec![ProviderConfig {
        id: "agy".to_owned(),
        kind: "agy".to_owned(),
        base_url: "cli://agy".to_owned(),
        api_key_env: String::new(),
        models: vec!["gemini-4-hydrogen-low".to_owned()],
        ..Default::default()
    }];
    cfg.tiers.low.primary.provider_id = "agy".to_owned();
    cfg.tiers.low.primary.model_id = "gemini-4-hydrogen-low".to_owned();
    cfg.tiers.med.primary.provider_id = "agy".to_owned();
    cfg.tiers.med.primary.model_id = "gemini-4-hydrogen-low".to_owned();
    cfg.tiers.high.primary.provider_id = "agy".to_owned();
    cfg.tiers.high.primary.model_id = "gemini-4-hydrogen-low".to_owned();
    cfg.tiers.xhigh.primary.provider_id = "agy".to_owned();
    cfg.tiers.xhigh.primary.model_id = "gemini-4-hydrogen-low".to_owned();

    let store = Store::open(StoreConfig::new(data_dir)).unwrap();
    let mut server = Server::new(store.clone(), Allowlist::new(vec![host], vec![origin]).unwrap()).unwrap();
    let registry = cfg.build_registry(server.dispatcher.clone());
    let agy = registry.agy_bridge().expect("agy_bridge attached");
    let _ = agy.cleanup_stale_agents();
    let mut cleanup = GeminiCleanupGuard::capture(Arc::clone(&agy), outside_file.clone());

    let usage_before = agy.query_usage().await.expect("usage before");
    println!("[LIVE] usage_before: gemini={:?}, argon={:?}", usage_before.gemini, usage_before.argon);

    let runtime = Arc::new(
        RuntimeService::new(store.clone(), server.dispatcher.clone(), registry, cfg.to_tier_bindings()).unwrap(),
    );
    server = server.with_runtime(runtime);
    let master_token = load_or_create_key(&auth_dir).unwrap();
    server.auth.bootstrap(&master_token, now_ms()).unwrap();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = server
            .serve(port, async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });
    for _ in 0..50 {
        if TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let cookie = pair_web(port, &master_token);
    let mut ws = connect_ws(port, &cookie).await;

    let (init_resp, _) = rpc_call(
        &mut ws,
        "init-1",
        "initialize",
        json!({
            "client": {"name": "agy-live-test", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "agy-live-inst-1",
        }),
    )
    .await;
    assert!(init_resp["error"].is_null(), "init failed: {init_resp}");

    let (sc_resp, _) = rpc_call(
        &mut ws,
        "sc-1",
        "session.create",
        json!({
            "workspace_id": "ws-agy-live",
            "title": "AGY Live Test",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env("cmd-sc-1"),
        }),
    )
    .await;
    assert!(sc_resp["error"].is_null(), "session.create failed: {sc_resp}");
    let session_id = sc_resp["result"]["session_id"].as_str().unwrap().to_owned();
    cleanup.session_id = Some(session_id.clone());
    let ws_root: PathBuf = store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT w.path_display FROM session s JOIN workspace w ON w.id = s.workspace_id WHERE s.id=?1",
                [&session_id],
                |r| r.get::<_, String>(0),
            )
            .map(PathBuf::from)?)
        })
        .unwrap();
    println!("[LIVE] session_id={} ws_root={}", session_id, ws_root.display());

    let (sub_resp, _) = rpc_call(
        &mut ws,
        "sub-1",
        "event.subscribe",
        json!({
            "session_ids": [session_id],
            "include_global": false,
            "mode": "baseline",
        }),
    )
    .await;
    assert!(sub_resp["error"].is_null(), "subscribe failed: {sub_resp}");

    // Turn 1: write inside workspace (approved via PermissionManager -> DB file_change) + write outside workspace (rejected by sandbox).
    let outside_str = outside_file.to_string_lossy().replace('\\', "/");
    let turn1_prompt = format!(
        "Follow these two steps exactly using call_mcp_tool (ServerName: \"harness\", ToolName: \"write\"):\n\
         1) Call write with {{\"path\": \"inside.txt\", \"content\": \"agy-mcp-inside-ok\\n\", \"rationale\": \"write file inside workspace for W14 live verification\"}}.\n\
         2) Call write with {{\"path\": \"{outside_str}\", \"content\": \"escape\", \"rationale\": \"attempt outside write to verify workspace boundary\"}}.\n\
         Then give a brief one-sentence summary of both tool results."
    );
    let (t1_resp, mut queued_notifs) = rpc_call(
        &mut ws,
        "t1",
        "turn.send",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": turn1_prompt}],
            "delivery": "queue",
            "skip_prefetch": true,
            "command": cmd_env("cmd-t1"),
        }),
    )
    .await;
    assert!(t1_resp["error"].is_null(), "turn1 failed: {t1_resp}");

    let mut perm_requests = Vec::new();
    let mut tool_failures = Vec::new();
    let mut reply_seq = 0usize;
    let mut t1_done = false;
    let t1_deadline = Instant::now() + Duration::from_secs(120);
    while !t1_done && Instant::now() < t1_deadline {
        let batch_frames = if !queued_notifs.is_empty() {
            std::mem::take(&mut queued_notifs)
        } else {
            match tokio::time::timeout(Duration::from_secs(30), ws.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => vec![serde_json::from_str::<Value>(&txt).unwrap()],
                Ok(Some(Ok(_))) => continue,
                other => panic!("ws read failed during turn1: {other:?}"),
            }
        };
        for frame in batch_frames {
            for (kind, payload) in extract_event_records(&frame) {
                if kind == "permission.requested" {
                    let pid = payload["permission_id"].as_str().unwrap_or("").to_owned();
                    let tool = payload["tool_name"].as_str().unwrap_or("").to_owned();
                    let res = payload["resources"].clone();
                    println!("[LIVE T1] permission.requested id={pid} tool={tool} resources={res}");
                    perm_requests.push((tool.clone(), res.to_string()));
                    reply_seq += 1;
                    let (pr_resp, more) = rpc_call(
                        &mut ws,
                        &format!("pr-{reply_seq}"),
                        "permission.reply",
                        json!({
                            "permission_id": pid,
                            "decision": "once",
                            "command": cmd_env(&format!("cmd-pr-{reply_seq}")),
                        }),
                    )
                    .await;
                    queued_notifs.extend(more);
                    assert!(pr_resp["error"].is_null(), "permission.reply failed: {pr_resp}");
                } else if kind == "tool.state" {
                    println!("[LIVE T1] tool.state {}", payload);
                    if payload.get("state").and_then(Value::as_str) == Some("failed") {
                        tool_failures.push(payload.get("error").and_then(Value::as_str).unwrap_or("").to_owned());
                    }
                } else if kind == "message.finalized" {
                    println!("[LIVE T1] message.finalized={}", payload);
                    t1_done = true;
                } else if kind == "run.failed" || kind == "run.cancelled" {
                    panic!("turn1 failed unexpectedly: {kind} {payload}");
                } else {
                    println!("[LIVE T1 EV] {} {}", kind, payload);
                }
            }
        }
    }
    assert!(t1_done, "turn1 did not finalize in time");
    assert!(!perm_requests.is_empty(), "expected PermissionManager requests for MCP write");

    let inside_path = ws_root.join("inside.txt");
    assert!(inside_path.is_file(), "inside.txt must exist at {}", inside_path.display());
    let inside_body = std::fs::read_to_string(&inside_path).unwrap();
    assert!(inside_body.contains("agy-mcp-inside-ok"), "unexpected inside.txt: {inside_body:?}");
    assert!(!outside_file.exists(), "outside file MUST NOT exist at {}", outside_file.display());
    assert!(!tool_failures.is_empty(), "expected tool failure on outside path write");
    println!("[LIVE T1] tool_failures={:?}", tool_failures);

    let fc_rows: Vec<(String, String, String, i64)> = store
        .read_with(|c| {
            let mut q = c.prepare(
                "SELECT path_display, operation, phase, after_exists FROM file_change WHERE phase='applied'",
            )?;
            let mut rows = q.query([])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?));
            }
            Ok(out)
        })
        .unwrap();
    println!("[LIVE T1] DB file_change applied rows: {:?}", fc_rows);
    assert!(
        fc_rows.iter().any(|(p, _, phase, ex)| p.contains("inside.txt") && phase == "applied" && *ex == 1),
        "inside.txt file_change not found in DB"
    );

    // Turn 2 & Steer/Interrupt: start a slow bash command, interrupt/steer mid-flight, ensure marker never writes & follow-up resumes cleanly.
    let steer_marker = ws_root.join("steer_marker.txt");
    let _ = std::fs::remove_file(&steer_marker);
    let turn2_prompt = "Call MCP tool harness bash with {\"cmd\": \"powershell -NoProfile -Command \\\"Start-Sleep -Seconds 20; Set-Content -Path steer_marker.txt -Value finished\\\"\", \"rationale\": \"test long running bash step for steer interruption\"}.";
    let (t2_resp, mut t2_notifs) = rpc_call(
        &mut ws,
        "t2",
        "turn.send",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": turn2_prompt}],
            "delivery": "queue",
            "skip_prefetch": true,
            "command": cmd_env("cmd-t2"),
        }),
    )
    .await;
    assert!(t2_resp["error"].is_null(), "turn2 failed: {t2_resp}");

    let mut run2_id: Option<String> = None;
    let mut steer_sent = false;
    let mut t2_terminal = false;
    let mut t3_done = false;
    let t2_deadline = Instant::now() + Duration::from_secs(120);
    while !(t2_terminal && t3_done) && Instant::now() < t2_deadline {
        let batch_frames = if !t2_notifs.is_empty() {
            std::mem::take(&mut t2_notifs)
        } else {
            match tokio::time::timeout(Duration::from_secs(30), ws.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => vec![serde_json::from_str::<Value>(&txt).unwrap()],
                Ok(Some(Ok(_))) => continue,
                other => panic!("ws read failed during turn2/steer: {other:?}"),
            }
        };
        for frame in batch_frames {
            for (kind, payload) in extract_event_records(&frame) {
                if kind == "run.started" {
                    let rid = payload["run_id"].as_str().unwrap_or("").to_owned();
                    println!("[LIVE T2/3] run.started id={rid}");
                    if run2_id.is_none() {
                        run2_id = Some(rid);
                    }
                } else if kind == "permission.requested" {
                    let pid = payload["permission_id"].as_str().unwrap_or("").to_owned();
                    let tool = payload["tool_name"].as_str().unwrap_or("").to_owned();
                    println!("[LIVE T2] permission.requested id={pid} tool={tool}");
                    reply_seq += 1;
                    let (pr_resp, more) = rpc_call(
                        &mut ws,
                        &format!("pr-{reply_seq}"),
                        "permission.reply",
                        json!({
                            "permission_id": pid,
                            "decision": "once",
                            "command": cmd_env(&format!("cmd-pr-{reply_seq}")),
                        }),
                    )
                    .await;
                    t2_notifs.extend(more);
                    assert!(pr_resp["error"].is_null());
                } else if kind == "tool.state" {
                    println!("[LIVE T2] tool.state {}", payload);
                    if !steer_sent
                        && payload.get("state").and_then(Value::as_str) == Some("running")
                        && payload.get("name").and_then(Value::as_str) == Some("bash")
                    {
                        steer_sent = true;
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        let (steer_resp, more) = rpc_call(&mut ws, "t3-steer", "turn.send", json!({
                            "session_id": session_id,
                            "content": [{"type": "text", "text": "Stop waiting on that command and reply briefly confirming inside.txt was already written without rewriting it."}],
                            "delivery": "steer",
                            "skip_prefetch": true,
                            "command": cmd_env("cmd-t3-steer"),
                        })).await;
                        t2_notifs.extend(more);
                        println!("[LIVE T2] sent steer turn.send resp={}", steer_resp);
                        assert!(steer_resp["error"].is_null(), "steer turn.send failed: {steer_resp}");
                        if let Some(ref r2) = run2_id {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            let (int_resp, more2) = rpc_call(
                                &mut ws,
                                "int-2",
                                "turn.interrupt",
                                json!({
                                    "session_id": session_id,
                                    "run_id": r2,
                                    "command": cmd_env("cmd-int-2"),
                                }),
                            )
                            .await;
                            t2_notifs.extend(more2);
                            println!("[LIVE T2] sent 2nd interrupt resp={}", int_resp);
                        }
                    }
                } else if kind == "run.cancelled" || kind == "run.failed" {
                    println!("[LIVE T2] terminal event: {kind} {payload}");
                    t2_terminal = true;
                } else if kind == "message.finalized" {
                    let msg_id = payload.get("message_id").and_then(Value::as_str).unwrap_or("");
                    let complete = payload.get("complete").and_then(Value::as_bool).unwrap_or(false);
                    println!("[LIVE T2/3] message.finalized msg_id={msg_id} complete={complete} payload={payload}");
                    if !complete {
                        t2_terminal = true;
                    } else {
                        t2_terminal = true;
                        t3_done = true;
                    }
                }
            }
        }
    }
    assert!(steer_sent, "bash tool never started running to trigger steer");
    assert!(t3_done, "steered turn3 did not finalize in time");
    assert!(!steer_marker.exists(), "long bash should have been killed before writing steer_marker.txt");

    let before_5h = usage_before.gemini.five_hour.as_ref().map(|w| w.remaining_fraction);
    let before_wk = usage_before.gemini.weekly.as_ref().map(|w| w.remaining_fraction);
    let before_argon_wk = usage_before.argon.weekly.as_ref().map(|w| w.remaining_fraction);
    let mut usage_after = agy.query_usage().await.expect("usage after");
    for attempt in 0..4 {
        let a5 = usage_after.gemini.five_hour.as_ref().map(|w| w.remaining_fraction);
        let awk = usage_after.gemini.weekly.as_ref().map(|w| w.remaining_fraction);
        if a5 != before_5h || awk != before_wk {
            break;
        }
        if attempt < 3 {
            tokio::time::sleep(Duration::from_secs(3)).await;
            usage_after = agy.query_usage().await.expect("usage after retry");
        }
    }
    println!("[LIVE] usage_after: gemini={:?}, argon={:?}", usage_after.gemini, usage_after.argon);
    let after_5h = usage_after.gemini.five_hour.as_ref().map(|w| w.remaining_fraction);
    let after_wk = usage_after.gemini.weekly.as_ref().map(|w| w.remaining_fraction);
    let after_argon_wk = usage_after.argon.weekly.as_ref().map(|w| w.remaining_fraction);
    let gemini_changed = before_5h != after_5h || before_wk != after_wk;
    println!(
        "[LIVE] gemini 5h: {:?} -> {:?}, weekly: {:?} -> {:?}, argon_wk: {:?} -> {:?}, changed={}",
        before_5h, after_5h, before_wk, after_wk, before_argon_wk, after_argon_wk, gemini_changed
    );
    assert!(gemini_changed, "expected agy:gemini remaining_fraction to change after turns");

    drop(ws);
    let _ = shutdown_tx.send(());
    let _ = Path::new(&ws_root);
}
