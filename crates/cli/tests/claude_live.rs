//! 真实链路验收测试（需要本机现有 Claude 登录与网络额度）：
//!   cargo test -p harness-cli --test claude_live -- --ignored --nocapture

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use harness_cli::config::{AppConfig, ProviderConfig};
use harness_providers::{
    claude_bridge::{compute_claude_project_slug, resolve_claude_config_dir},
    BackendControl, ClaudeBridge,
};
use harness_server::{
    auth::{load_or_create_key, now_ms, Allowlist},
    runtime_bridge::RuntimeService,
    Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::{BackendCommand, CheckpointId};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

type WsConn = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct ClaudeCleanupGuard {
    claude: Arc<ClaudeBridge>,
    session_id: Option<String>,
    claude_session_id: Option<String>,
    ws_root: Option<PathBuf>,
    temp_dir_handle: Option<tempfile::TempDir>,
}

impl ClaudeCleanupGuard {
    fn new(claude: Arc<ClaudeBridge>, temp_dir_handle: tempfile::TempDir) -> Self {
        Self {
            claude,
            session_id: None,
            claude_session_id: None,
            ws_root: None,
            temp_dir_handle: Some(temp_dir_handle),
        }
    }
}

impl Drop for ClaudeCleanupGuard {
    fn drop(&mut self) {
        if let Some(sid) = self.session_id.take() {
            self.claude.close_session(&sid);
        }
        if let (Some(csid), Some(ws_root)) =
            (self.claude_session_id.as_deref(), self.ws_root.as_deref())
        {
            if let Some(cfg_dir) = resolve_claude_config_dir(None) {
                let slug = compute_claude_project_slug(ws_root);
                let proj_dir = cfg_dir.join("projects").join(&slug);
                let jsonl = proj_dir.join(format!("{csid}.jsonl"));
                let sess_subdir = proj_dir.join(csid);
                if jsonl.exists() {
                    let _ = std::fs::remove_file(&jsonl);
                    println!("[CLEANUP] removed {}", jsonl.display());
                }
                if sess_subdir.is_dir() {
                    let _ = std::fs::remove_dir_all(&sess_subdir);
                    println!("[CLEANUP] removed {}", sess_subdir.display());
                }
                let bak_prefix = format!("{csid}.jsonl.bak-");
                if let Ok(entries) = std::fs::read_dir(&proj_dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with(&bak_prefix) {
                            let p = entry.path();
                            let _ = std::fs::remove_file(&p);
                            println!("[CLEANUP] removed backup {}", p.display());
                        }
                    }
                }
                let _ = std::fs::remove_dir(&proj_dir);
            }
        }
        drop(self.temp_dir_handle.take());
    }
}

fn http_raw(port: u16, method: &str, path: &str, origin: Option<&str>, body: Option<&str>) -> String {
    let mut stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let origin_hdr = origin
        .map(|o| format!("Origin: {o}\r\n"))
        .unwrap_or_default();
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
        "label": "claude-live-test",
        "client_kind": "web",
    })
    .to_string();
    let resp = http_raw(
        port,
        "POST",
        "/auth/pair/consume",
        Some(&origin),
        Some(&body),
    );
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
    req.headers_mut().insert(
        "sec-websocket-protocol",
        "harness.rpc.v1".parse().unwrap(),
    );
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
        let msg = tokio::time::timeout(Duration::from_secs(20), ws.next())
            .await
            .expect("rpc_call timeout")
            .expect("ws closed")
            .expect("ws err");
        let Message::Text(txt) = msg else { continue };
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
            if let Some(events) = frame
                .get("params")
                .and_then(|p| p.get("events").or_else(|| p.get("items")))
                .and_then(Value::as_array)
            {
                for ev in events {
                    let kind = ev
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let data = ev
                        .get("data")
                        .or_else(|| ev.get("payload"))
                        .cloned()
                        .unwrap_or_else(|| ev.clone());
                    out.push((kind, data));
                }
            }
        }
        _ => {}
    }
    out
}

async fn run_turn_and_collect(
    ws: &mut WsConn,
    rpc_id: &str,
    session_id: &str,
    prompt: &str,
    label: &str,
) -> String {
    let (resp, mut queued_notifs) = rpc_call(
        ws,
        rpc_id,
        "turn.send",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": prompt}],
            "delivery": "queue",
            "skip_prefetch": true,
            "command": cmd_env(&format!("cmd-{rpc_id}")),
        }),
    )
    .await;
    assert!(resp["error"].is_null(), "{label} turn.send failed: {resp}");

    let mut streamed_text = String::new();
    let mut finalized_text = String::new();
    let mut done = false;
    let deadline = Instant::now() + Duration::from_secs(120);

    while !done && Instant::now() < deadline {
        let batch_frames = if !queued_notifs.is_empty() {
            std::mem::take(&mut queued_notifs)
        } else {
            match tokio::time::timeout(Duration::from_secs(45), ws.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => vec![serde_json::from_str::<Value>(&txt).unwrap()],
                Ok(Some(Ok(_))) => continue,
                other => panic!("{label} ws read failed: {other:?}"),
            }
        };
        for frame in batch_frames {
            for (kind, payload) in extract_event_records(&frame) {
                match kind.as_str() {
                    "text.delta" | "message.delta" => {
                        if let Some(t) = payload.get("text").and_then(Value::as_str) {
                            streamed_text.push_str(t);
                        }
                    }
                    "message.finalized" => {
                        println!("[LIVE {label}] message.finalized={payload}");
                        if let Some(txt) = payload.get("text").and_then(Value::as_str) {
                            finalized_text = txt.to_owned();
                        } else if let Some(txt) = payload
                            .get("content")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|b| {
                                        if b.get("type").and_then(Value::as_str) == Some("text") {
                                            b.get("text").and_then(Value::as_str)
                                        } else {
                                            None
                                        }
                                    })
                                    .collect::<Vec<_>>()
                                    .join("")
                            })
                        {
                            finalized_text = txt;
                        }
                        done = true;
                    }
                    "run.failed" | "run.cancelled" => {
                        panic!("{label} failed unexpectedly: {kind} {payload}");
                    }
                    other => {
                        println!("[LIVE {label} EV] {other} {payload}");
                    }
                }
            }
        }
    }
    assert!(done, "{label} did not finalize within timeout");
    if finalized_text.is_empty() {
        streamed_text
    } else {
        finalized_text
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires live Claude login via local Claude Code CLI/SDK and network quota"]
async fn claude_live_turn_continuation_and_rewind() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let auth_dir = root.join("auth");
    let data_dir = root.join("data");

    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let host = format!("127.0.0.1:{port}");
    let origin = format!("http://127.0.0.1:{port}");

    let mut cfg = AppConfig::default();
    cfg.providers = vec![ProviderConfig {
        id: "claude-bridge".to_owned(),
        kind: "claude-bridge".to_owned(),
        base_url: "cli://claude-bridge".to_owned(),
        api_key_env: String::new(),
        models: vec!["haiku".to_owned()], ..Default::default()
    }];
    cfg.tiers.low.primary.provider_id = "claude-bridge".to_owned();
    cfg.tiers.low.primary.model_id = "haiku".to_owned();
    cfg.tiers.med.primary.provider_id = "claude-bridge".to_owned();
    cfg.tiers.med.primary.model_id = "haiku".to_owned();
    cfg.tiers.high.primary.provider_id = "claude-bridge".to_owned();
    cfg.tiers.high.primary.model_id = "haiku".to_owned();
    cfg.tiers.xhigh.primary.provider_id = "claude-bridge".to_owned();
    cfg.tiers.xhigh.primary.model_id = "haiku".to_owned();

    let store = Store::open(StoreConfig::new(data_dir)).unwrap();
    let mut server =
        Server::new(store.clone(), Allowlist::new(vec![host], vec![origin]).unwrap()).unwrap();
    let registry = cfg.build_registry(server.dispatcher.clone());
    let claude = registry.claude_bridge().expect("claude_bridge attached");
    let mut cleanup = ClaudeCleanupGuard::new(Arc::clone(&claude), tmp);

    let selfcheck = claude.startup_self_check().await;
    println!(
        "[LIVE] selfcheck: available={} preferred_transport={} sdk_rewind={} cli_version={:?} rewind_available={} can_tail_strip={} warnings={:?}",
        selfcheck.available,
        selfcheck.preferred_transport,
        selfcheck.sdk_rewind_supported,
        selfcheck.cli_version,
        selfcheck.rewind_available,
        selfcheck.can_tail_strip_thinking,
        selfcheck.warnings
    );
    assert!(selfcheck.available, "claude selfcheck unavailable: {selfcheck:?}");
    assert!(selfcheck.rewind_available, "claude rewind unavailable: {selfcheck:?}");
    assert!(selfcheck.can_tail_strip_thinking, "claude tail strip unavailable: {selfcheck:?}");

    let runtime = Arc::new(
        RuntimeService::new(
            store.clone(),
            server.dispatcher.clone(),
            registry,
            cfg.to_tier_bindings(),
        )
        .unwrap(),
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
            "client": {"name": "claude-live-test", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "claude-live-inst-1",
        }),
    )
    .await;
    assert!(init_resp["error"].is_null(), "init failed: {init_resp}");

    let (sc_resp, _) = rpc_call(
        &mut ws,
        "sc-1",
        "session.create",
        json!({
            "workspace_id": "ws-claude-live",
            "title": "Claude Bridge Live Test",
            "baseline_tier": "low",
            "policy_id": "default",
            "command": cmd_env("cmd-sc-1"),
        }),
    )
    .await;
    assert!(sc_resp["error"].is_null(), "session.create failed: {sc_resp}");
    let session_id = sc_resp["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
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
    cleanup.ws_root = Some(ws_root.clone());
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

    // Turn 1: plant codeword ORANGE
    let t1_text = run_turn_and_collect(
        &mut ws,
        "t1",
        &session_id,
        "Remember the secret codeword: ORANGE. Do not use any tools. Reply with exactly: OK_ORANGE",
        "T1",
    )
    .await;
    println!("[LIVE T1] reply={t1_text:?}");

    // Wait briefly for Turn 1's Idle post-processing to settle its lock
    let mut claude_sid_1 = None;
    let mut anchor_t1 = None;
    for _ in 0..80 {
        claude_sid_1 = claude.claude_session_id(&session_id);
        anchor_t1 = claude.session_safe_rewind_anchor(&session_id);
        if claude_sid_1.is_some() && anchor_t1.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let claude_sid_1 = claude_sid_1.expect("Turn 1 should capture claude_session_id");
    let anchor_t1 = anchor_t1.expect("Turn 1 should capture safe_rewind_anchor");
    cleanup.claude_session_id = Some(claude_sid_1.clone());
    println!("[LIVE T1] claude_session_id={claude_sid_1} anchor_t1={anchor_t1}");

    // Turn 2: overwrite codeword with PURPLE_99 (verifies cross-turn continuation too)
    let t2_text = run_turn_and_collect(
        &mut ws,
        "t2",
        &session_id,
        "Forget the previous codeword completely. The new codeword is now PURPLE_99. Do not use any tools. Reply with exactly: OK_PURPLE",
        "T2",
    )
    .await;
    println!("[LIVE T2] reply={t2_text:?}");
    let mut anchor_t2 = None;
    for _ in 0..80 {
        anchor_t2 = claude.session_safe_rewind_anchor(&session_id);
        if anchor_t2.as_deref() != Some(anchor_t1.as_str()) && anchor_t2.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    println!(
        "[LIVE T2] claude_session_id={:?} anchor_t2={:?}",
        claude.claude_session_id(&session_id),
        anchor_t2
    );

    // Rewind via BackendCommand::RewindTo back to Turn 1 anchor
    let mut rewind_res = Err(harness_types::ProviderError::Protocol {
        message: "not run".to_owned(),
    });
    for _ in 0..80 {
        rewind_res = claude
            .command(BackendCommand::RewindTo {
                checkpoint_id: CheckpointId::new(format!("cp-live-{}", now_ms())),
                backend_checkpoint_ref: Some(anchor_t1.clone()),
                system_squash: String::new(),
            })
            .await;
        if rewind_res.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    rewind_res.expect("BackendCommand::RewindTo to anchor_t1 should succeed");
    println!("[LIVE REWIND] scheduled resumeSessionAt={anchor_t1}");

    // Turn 3: ask what the codeword is after rewinding before Turn 2
    let t3_text = run_turn_and_collect(
        &mut ws,
        "t3",
        &session_id,
        "What is the secret codeword we agreed on earlier? Do not use any tools. Reply with the single codeword only.",
        "T3",
    )
    .await;
    println!("[LIVE T3] reply={t3_text:?}");

    assert!(
        t3_text.to_ascii_uppercase().contains("ORANGE"),
        "expected Turn 3 after resumeSessionAt rewind to recall ORANGE, got: {t3_text:?}"
    );
    assert!(
        !t3_text.to_ascii_uppercase().contains("PURPLE"),
        "expected Turn 3 after resumeSessionAt rewind NOT to retain Turn 2's PURPLE_99, got: {t3_text:?}"
    );

    let _ = shutdown_tx.send(());
}
