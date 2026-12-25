//! P1a 端到端集成验收测试（W11，不联网）/ P1a end-to-end acceptance tests (W11, offline).
//!
//! 覆盖：
//! - 假 RequestProvider（录制流）在本机起完整服务
//! - WS 客户端走完：配对 -> initialize -> session.create -> event.subscribe -> turn.send -> 流式 live.block 与 message.finalized -> 断线 -> resume 零丢失零重复
//! - 节省上下文（ultra_saver，预取默认关闭）与原生经典模式（vanilla_classic 全关）双模式全链路
//! - tier.set 改绑档位后，下一回合确实走新档位/模型
//! - 静态 web/dist 托管与缺失降级

use crate::support::{cmd_env, rpc_call, FakeModel, TestServer, WsConn};
use std::{collections::BTreeSet, time::Duration};

use futures_util::{SinkExt, StreamExt};
use harness_types::{ids::CallId, tiers::ThinkingLevel, ModelEvent};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

async fn run_full_chain_for_preset(harness: &TestServer, token: &str, preset: &str, expected_prefetch_action: &str) {
    let mut ws = harness.connect_ws(token).await;

    // 1. initialize，核对 capabilities.methods
    let (init_resp, _) = rpc_call(
        &mut ws,
        "init-1",
        "initialize",
        json!({
            "client": {"name": "p1a-test", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-1"
        }),
    )
    .await;
    assert!(init_resp["error"].is_null(), "init failed: {init_resp}");
    let methods = init_resp["result"]["capabilities"]["methods"].as_array().expect("methods array");
    for required in [
        "session.create",
        "session.list",
        "history.search",
        "session.revert",
        "session.compact",
        "turn.send",
        "turn.interrupt",
        "permission.reply",
        "tier.set",
        "features.set",
        "event.subscribe",
    ] {
        assert!(methods.iter().any(|m| m.as_str() == Some(required)), "missing capability {required}");
    }
    let log_epoch = init_resp["result"]["log_epoch"].as_str().expect("log_epoch").to_owned();

    // 2. 切换特性预设（节省上下文 vs 原生经典模式）
    let (fset_resp, _) = rpc_call(
        &mut ws,
        "fset-1",
        "features.set",
        json!({
            "scope": "machine",
            "preset": preset,
            "command": cmd_env(&format!("cmd-fset-{preset}")),
        }),
    )
    .await;
    assert!(fset_resp["error"].is_null(), "features.set failed: {fset_resp}");

    let (fget_resp, _) = rpc_call(&mut ws, "fget-1", "features.get", json!({"scope": "machine"})).await;
    assert_eq!(fget_resp["result"]["active_preset"], json!(preset));

    // 3. session.create + session.list
    let (create_resp, _) = rpc_call(
        &mut ws,
        "sc-1",
        "session.create",
        json!({
            "workspace_id": format!("ws-{preset}"),
            "title": format!("Session {preset}"),
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env(&format!("cmd-sc-{preset}")),
        }),
    )
    .await;
    assert!(create_resp["error"].is_null(), "session.create failed: {create_resp}");
    let session_id = create_resp["result"]["session_id"].as_str().expect("session_id").to_owned();

    let (list_resp, _) = rpc_call(&mut ws, "sl-1", "session.list", json!({})).await;
    assert!(list_resp["result"]["items"].as_array().unwrap().iter().any(|s| s["session_id"] == session_id));

    // 4. event.subscribe (baseline)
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
    let sub_key = sub_resp["result"]["subscription_key"].as_str().expect("subscription_key").to_owned();

    // 5. turn.send，接收流式 live.block 与 message.finalized
    harness.model.push_text(&["hello ", "streaming ", "world!"]);
    let (turn_resp, mut pre_notifs) = rpc_call(
        &mut ws,
        "turn-1",
        "turn.send",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": "Say hello"}],
            "delivery": "queue",
            "command": cmd_env(&format!("cmd-turn1-{preset}")),
        }),
    )
    .await;
    assert!(turn_resp["error"].is_null(), "turn.send failed: {turn_resp}");

    let mut live_texts = Vec::new();
    let mut finalized_text = None;
    let mut prefetch_action = None;
    let mut last_gseq: u64 = 0;

    let collect_until = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut buffered = std::mem::take(&mut pre_notifs);
    while tokio::time::Instant::now() < collect_until {
        let item = if !buffered.is_empty() {
            buffered.remove(0)
        } else {
            let msg = tokio::time::timeout(Duration::from_secs(30), ws.next())
                .await
                .expect("stream timeout")
                .expect("ws closed")
                .expect("ws err");
            let Message::Text(t) = msg else { continue };
            serde_json::from_str(&t).unwrap()
        };
        match item["method"].as_str() {
            Some("stream.snapshot") => {
                if let Some(txt) = item["params"]["text"].as_str() {
                    live_texts.push(txt.to_owned());
                }
            }
            Some("event") => {
                if let Some(g) = item["params"]["gseq"].as_str().and_then(|s| s.parse::<u64>().ok()) {
                    last_gseq = last_gseq.max(g);
                }
                match item["params"]["type"].as_str() {
                    Some("prefetch.completed") => {
                        prefetch_action = item["params"]["data"]["action"].as_str().map(str::to_owned);
                    }
                    Some("message.finalized") if item["params"]["data"]["role"] == "assistant" => {
                        finalized_text = item["params"]["data"]["text"].as_str().map(str::to_owned);
                        break;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    assert!(!live_texts.is_empty(), "[{preset}] expected streaming live.block notifications, got none");
    assert_eq!(
        finalized_text.as_deref(),
        Some("hello streaming world!"),
        "[{preset}] expected finalized assistant text"
    );
    assert_eq!(prefetch_action.as_deref(), Some(expected_prefetch_action), "[{preset}] unexpected prefetch action");
    assert!(last_gseq > 0, "[{preset}] expected non-zero gseq");

    // 6. 断线 -> 离线期间产生新回合 -> resume 补发零丢失零重复
    drop(ws);

    harness.model.push_text(&["missed ", "while ", "offline"]);
    let mut ws2 = harness.connect_ws(token).await;
    let _ = rpc_call(
        &mut ws2,
        "init-2",
        "initialize",
        json!({
            "client": {"name": "p1a-test-2", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-2"
        }),
    )
    .await;
    let (sub2, _) = rpc_call(
        &mut ws2,
        "sub-2",
        "event.subscribe",
        json!({
            "session_ids": [session_id],
            "include_global": false,
            "mode": "baseline",
        }),
    )
    .await;
    assert!(sub2["error"].is_null());
    let (turn2, _) = rpc_call(
        &mut ws2,
        "turn-2",
        "turn.send",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": "Turn while offline"}],
            "delivery": "queue",
            "command": cmd_env(&format!("cmd-turn2-{preset}")),
        }),
    )
    .await;
    assert!(turn2["error"].is_null());
    // 等 ws2 确认第二回合已落库完成 / Wait for turn 2 to finalize on ws2.
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(30), ws2.next()).await.unwrap().unwrap().unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event"
            && v["params"]["type"] == "message.finalized"
            && v["params"]["data"]["role"] == "assistant"
        {
            break;
        }
    }
    drop(ws2);

    // 原客户端用 last_gseq 做 resume，验证零丢失零重复
    let mut ws_resumed = harness.connect_ws(token).await;
    let _ = rpc_call(
        &mut ws_resumed,
        "init-r",
        "initialize",
        json!({
            "client": {"name": "p1a-test", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-1"
        }),
    )
    .await;
    let (res_resp, _) = rpc_call(
        &mut ws_resumed,
        "sub-r",
        "event.subscribe",
        json!({
            "session_ids": [session_id],
            "include_global": false,
            "mode": "resume",
            "cursor": {
                "subscription_key": sub_key,
                "log_epoch": log_epoch,
                "gseq": last_gseq.to_string(),
            }
        }),
    )
    .await;
    assert!(res_resp["error"].is_null(), "resume failed: {res_resp}");

    let mut resumed_gseqs = Vec::new();
    let mut resumed_finalized = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout(Duration::from_millis(250), ws_resumed.next()).await
        else {
            if resumed_finalized.is_some() {
                break;
            }
            continue;
        };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event" {
            let g: u64 = v["params"]["gseq"].as_str().unwrap().parse().unwrap();
            assert!(g > last_gseq, "[{preset}] duplicate event gseq={g} <= cursor={last_gseq}");
            resumed_gseqs.push(g);
            if v["params"]["type"] == "message.finalized" {
                resumed_finalized = v["params"]["data"]["text"].as_str().map(str::to_owned);
            }
        }
    }
    let unique: BTreeSet<u64> = resumed_gseqs.iter().copied().collect();
    assert_eq!(unique.len(), resumed_gseqs.len(), "[{preset}] duplicate gseqs in resume");
    assert_eq!(resumed_finalized.as_deref(), Some("missed while offline"), "[{preset}] resume missed finalized turn 2");

    // 7. Search over the same authenticated socket after resume, without sending another turn.
    let (found, _) = rpc_call(
        &mut ws_resumed,
        "find-1",
        "history.search",
        json!({"session_id":session_id,"query":"while offline","limit":1}),
    )
    .await;
    let first = &found["result"]["hits"][0];
    assert_eq!(first["role"], "assistant", "{found}");
    assert_eq!(first["snippet"], "missed while offline");
    let (older, _) = rpc_call(
        &mut ws_resumed,
        "find-2",
        "history.search",
        json!({"session_id":session_id,"query":"while offline","cursor":found["result"]["next_cursor"]}),
    )
    .await;
    let second = &older["result"]["hits"][0];
    assert_eq!(second["role"], "user", "{older}");
    assert_eq!(second["snippet"], "Turn while offline");
    assert_eq!(older["result"]["through_seq"], found["result"]["through_seq"]);

    // 8. ledger.get answers; a method that does not exist is refused.
    let (ledger, _) = rpc_call(&mut ws_resumed, "ledger-1", "ledger.get", json!({"session_id": session_id})).await;
    assert!(ledger["error"].is_null(), "[{preset}] ledger.get failed: {ledger}");
    assert!(ledger["result"]["notes"].is_array(), "[{preset}] ledger.get notes missing: {ledger}");
    let (unknown, _) = rpc_call(&mut ws_resumed, "unknown-1", "ledger.unknown", json!({})).await;
    assert_eq!(unknown["error"]["code"], -32601);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1a_end_to_end_dual_presets_resume_and_tier_rebind() {
    // 1) 未提供 web/dist 时服务不崩溃，根路径返回占位页
    let harness = TestServer::start(None).await;
    let health = harness.http_raw("GET", "/healthz", None, None);
    assert!(health.starts_with("HTTP/1.1 200"));
    let root = harness.http_raw("GET", "/", None, None);
    assert!(root.starts_with("HTTP/1.1 200"));
    assert!(root.contains("Harness RPC v1"));

    let token = harness.pair_web("p1a-device");

    // 2) 节省上下文（ultra_saver，预取默认关闭）全链路
    run_full_chain_for_preset(&harness, &token, "ultra_saver", "skipped").await;

    // 3) 原生经典模式（vanilla_classic 全关）全链路
    run_full_chain_for_preset(&harness, &token, "vanilla_classic", "skipped").await;

    // 4) tier.set 改绑 med 档位到 model-b，验证下一回合确实走新模型
    let mut ws = harness.connect_ws(&token).await;
    let _ = rpc_call(
        &mut ws,
        "init-t",
        "initialize",
        json!({
            "client": {"name": "p1a-tier", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-tier"
        }),
    )
    .await;

    let (sc, _) = rpc_call(
        &mut ws,
        "sc-t",
        "session.create",
        json!({
            "workspace_id": "ws-tier",
            "title": "Tier Rebind Test",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env("cmd-sc-tier"),
        }),
    )
    .await;
    let sid = sc["result"]["session_id"].as_str().unwrap().to_owned();
    let _ = rpc_call(
        &mut ws,
        "sub-t",
        "event.subscribe",
        json!({"session_ids": [sid], "include_global": false, "mode": "baseline"}),
    )
    .await;

    // 第一回合应走初始绑定的 model-a
    let _ = harness.model.take_requests();
    harness.model.push_text(&["turn-a"]);
    let _ = rpc_call(
        &mut ws,
        "t-a",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "before rebind"}],
            "delivery": "queue",
            "command": cmd_env("cmd-t-a"),
        }),
    )
    .await;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event"
            && v["params"]["type"] == "message.finalized"
            && v["params"]["data"]["role"] == "assistant"
        {
            break;
        }
    }
    let reqs_before = harness.model.take_requests();
    assert_eq!(reqs_before.last().unwrap().model_id, "model-a");

    // 调用 tier.set 将 med 档位改绑到 model-b + high thinking
    let (tset, _) = rpc_call(
        &mut ws,
        "tier-set-1",
        "tier.set",
        json!({
            "scope": "machine",
            "tier": "med",
            "primary": {
                "provider_id": "fake",
                "model_id": "model-b",
                "default_thinking": "high"
            },
            "command": cmd_env("cmd-tier-set"),
        }),
    )
    .await;
    assert!(tset["error"].is_null(), "tier.set failed: {tset}");

    // 下一回合必须走新档位/模型 model-b
    harness.model.push_text(&["turn-b"]);
    let _ = rpc_call(
        &mut ws,
        "t-b",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "after rebind"}],
            "delivery": "queue",
            "command": cmd_env("cmd-t-b"),
        }),
    )
    .await;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event"
            && v["params"]["type"] == "message.finalized"
            && v["params"]["data"]["role"] == "assistant"
        {
            break;
        }
    }
    let reqs_after = harness.model.take_requests();
    let last_req = reqs_after.last().expect("second turn request");
    assert_eq!(last_req.model_id, "model-b");
    assert_eq!(last_req.thinking, ThinkingLevel::High);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn static_web_dist_serves_index_and_assets_when_present() {
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("index.html"), "<html><body>Custom Web UI</body></html>").unwrap();
    std::fs::create_dir_all(dist.path().join("assets")).unwrap();
    std::fs::write(dist.path().join("assets/app.js"), "console.log('ok');").unwrap();

    let harness = TestServer::start(Some(dist.path().to_path_buf())).await;
    let root = harness.http_raw("GET", "/", None, None);
    assert!(root.starts_with("HTTP/1.1 200"));
    assert!(root.contains("Custom Web UI"));

    let asset = harness.http_raw("GET", "/assets/app.js", None, None);
    assert!(asset.starts_with("HTTP/1.1 200"));
    assert!(asset.contains("console.log('ok')"));
}
async fn init_and_sub(
    harness: &TestServer,
    token: &str,
    inst: &str,
    workspace: &str,
    preset: &str,
) -> (WsConn, String) {
    let mut ws = harness.connect_ws(token).await;
    let (init_resp, _) = rpc_call(
        &mut ws,
        "init",
        "initialize",
        json!({
            "client": {"name": inst, "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": inst,
        }),
    )
    .await;
    assert!(init_resp["error"].is_null(), "init failed: {init_resp}");

    let (fset, _) = rpc_call(
        &mut ws,
        "fset",
        "features.set",
        json!({
            "scope": "machine",
            "preset": preset,
            "command": cmd_env(&format!("cmd-fset-{inst}-{preset}")),
        }),
    )
    .await;
    assert!(fset["error"].is_null(), "features.set failed: {fset}");

    let (sc, _) = rpc_call(
        &mut ws,
        "sc",
        "session.create",
        json!({
            "workspace_id": workspace,
            "title": format!("Session {inst}"),
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env(&format!("cmd-sc-{inst}")),
        }),
    )
    .await;
    assert!(sc["error"].is_null(), "session.create failed: {sc}");
    let sid = sc["result"]["session_id"].as_str().unwrap().to_owned();

    let (sub, _) = rpc_call(
        &mut ws,
        "sub",
        "event.subscribe",
        json!({"session_ids": [sid], "include_global": false, "mode": "baseline"}),
    )
    .await;
    assert!(sub["error"].is_null(), "subscribe failed: {sub}");
    (ws, sid)
}

async fn collect_until_finalized(ws: &mut WsConn, auto_reply_once: bool) -> (Vec<Value>, Vec<Value>) {
    let mut events = Vec::new();
    let mut live = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut perm_idx = 0usize;
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timeout waiting for message.finalized; collected {} events",
            events.len()
        );
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("ws event timeout")
            .expect("ws closed")
            .expect("ws error");
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        match v["method"].as_str() {
            Some("stream.snapshot") => live.push(v),
            Some("event") => {
                let ev_type = v["params"]["type"].as_str().unwrap_or("");
                if auto_reply_once && ev_type == "permission.requested" {
                    let pid = v["params"]["data"]["permission_id"].as_str().unwrap().to_owned();
                    perm_idx += 1;
                    let req = json!({
                        "jsonrpc": "2.0",
                        "id": format!("perm-auto-{perm_idx}"),
                        "method": "permission.reply",
                        "params": {
                            "permission_id": pid,
                            "decision": "once",
                            "command": cmd_env(&format!("cmd-perm-{pid}-{perm_idx}")),
                        }
                    });
                    ws.send(Message::Text(req.to_string().into())).await.unwrap();
                }
                // 用户/工具消息不是回合终态，失败正文也须等待收尾屏障 / User/tool messages are not terminal; failed text also waits for finalization.
                let done = ev_type == "run.finished";
                events.push(v);
                if done {
                    break;
                }
            }
            _ => {}
        }
    }
    (events, live)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w11_real_tool_execution_dual_presets_and_multistep_retirement() {
    let harness = TestServer::start(None).await;
    let token = harness.pair_web("tool-device");
    let ws_dir = tempfile::tempdir().unwrap();
    let sample_file = ws_dir.path().join("hello.txt");
    std::fs::write(&sample_file, "line1-alpha\nline2-beta\n").unwrap();
    let ws_str = ws_dir.path().to_string_lossy().to_string();

    // 1. ultra_saver：rationale 正反 + 真实 run_code(h.read) + permission + run_code(h.write) + preflight + 活块退役
    let (mut ws, sid) = init_and_sub(&harness, &token, "inst-tools-us", &ws_str, "ultra_saver").await;

    // Step 1a: run_code without rationale reads a real file
    harness.model.push_events(
        vec![
            ModelEvent::ToolCall {
                call_id: CallId::new("c_no_rat"),
                name: "run_code".to_owned(),
                input: json!({"code": "return 'NO_RATIONALE: ' + (await h.read('hello.txt')).content;"}),
            },
            ModelEvent::Finished { finish_reason: "tool_calls".to_owned(), native_finish_reason: None },
        ],
        Duration::from_millis(10),
    );
    // Step 1b: run_code with optional rationale -> real file read via h.read
    harness.model.push_events(
        vec![
            ModelEvent::TextDelta { text: "checking file... ".to_owned() },
            ModelEvent::ToolCall {
                call_id: CallId::new("c_good_read"),
                name: "run_code".to_owned(),
                input: json!({
                    "code": "const r = await h.read('hello.txt'); return r.content;",
                    "rationale": "Read workspace hello.txt via run_code h.read to verify contents"
                }),
            },
            ModelEvent::Finished { finish_reason: "tool_calls".to_owned(), native_finish_reason: None },
        ],
        Duration::from_millis(10),
    );
    // Step 1c: run_code calling h.write with valid rationale -> triggers permission + preflight
    harness.model.push_events(
        vec![
            ModelEvent::ToolCall {
                call_id: CallId::new("c_write"),
                name: "run_code".to_owned(),
                input: json!({
                    "code": "return await h.write('created.txt', 'written-by-gateway\\n');",
                    "rationale": "Create created.txt inside workspace via run_code h.write"
                }),
            },
            ModelEvent::Finished { finish_reason: "tool_calls".to_owned(), native_finish_reason: None },
        ],
        Duration::from_millis(10),
    );
    // Step 1e: final response
    harness.model.push_events(
        vec![
            ModelEvent::TextDelta { text: "all-tools-verified".to_owned() },
            FakeModel::usage_event(),
            ModelEvent::Finished { finish_reason: "stop".to_owned(), native_finish_reason: None },
        ],
        Duration::from_millis(10),
    );

    let _ = harness.model.take_requests();
    let (tsend, _) = rpc_call(
        &mut ws,
        "ts-us",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "Run tools"}],
            "delivery": "queue",
            "command": cmd_env("cmd-ts-tools-us"),
        }),
    )
    .await;
    assert!(tsend["error"].is_null());

    let (events, live) = collect_until_finalized(&mut ws, true).await;
    assert_eq!(
        std::fs::read_to_string(ws_dir.path().join("created.txt")).unwrap(),
        "written-by-gateway\n",
        "write tool should have written real file"
    );
    assert!(
        events.iter().any(|e| e["params"]["type"] == "preflight.checked"),
        "expected preflight.checked on ultra_saver write"
    );
    assert!(!live.is_empty(), "expected live blocks in multi-step turn");
    let fin_ev = events
        .iter()
        .rev()
        .find(|e| e["params"]["type"] == "message.finalized" && e["params"]["data"]["role"] == "assistant")
        .unwrap();
    let fin_msg_id = fin_ev["params"]["data"]["message_id"].as_str().unwrap();
    let mut prev_rev = 0u64;
    for lb in &live {
        assert_eq!(lb["params"]["message_id"].as_str(), Some(fin_msg_id));
        let rev = lb["params"]["rev"].as_str().unwrap().parse::<u64>().unwrap();
        assert!(rev > prev_rev, "expected monotonic rev in multi-step turn");
        prev_rev = rev;
    }
    let fin_gseq = fin_ev["params"]["gseq"].as_str().unwrap().to_owned();

    let reqs = harness.model.take_requests();
    let tool_req_str = serde_json::to_string(&reqs).unwrap();
    assert!(!tool_req_str.contains("MISSING_RATIONALE"));
    assert!(tool_req_str.contains("NO_RATIONALE: line1-alpha"), "missing rationale must not block file reads");
    assert!(tool_req_str.contains("line1-alpha"), "expected real file content");
    for request in reqs.iter().filter(|r| r.run_id.as_str() != "prefetch") {
        let tools = request.tools_schema["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "run_code"));
        assert!(tools.iter().any(|t| t["name"] == "effort"));
        assert!(!tools.iter().any(|t| t["name"] == "read"));
    }

    // Item 8: post-turn resume after finalized gseq must NOT replay stale live blocks
    drop(ws);
    let mut ws_res = harness.connect_ws(&token).await;
    let (init_res, _) = rpc_call(
        &mut ws_res,
        "init-res",
        "initialize",
        json!({
            "client": {"name": "res", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-res"
        }),
    )
    .await;
    let log_epoch = init_res["result"]["log_epoch"].as_str().unwrap().to_owned();
    let (base_sub, _) = rpc_call(
        &mut ws_res,
        "sub-res-base",
        "event.subscribe",
        json!({"session_ids": [sid], "include_global": false, "mode": "baseline"}),
    )
    .await;
    let sub_key = base_sub["result"]["subscription_key"].as_str().unwrap().to_owned();
    let mut ws_res2 = harness.connect_ws(&token).await;
    let _ = rpc_call(
        &mut ws_res2,
        "init-res-2",
        "initialize",
        json!({
            "client": {"name": "res2", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-res"
        }),
    )
    .await;
    let (res_acc, mut res_notifs) = rpc_call(
        &mut ws_res2,
        "sub-res",
        "event.subscribe",
        json!({
            "session_ids": [sid],
            "include_global": false,
            "mode": "resume",
            "cursor": {
                "subscription_key": sub_key,
                "log_epoch": log_epoch,
                "gseq": fin_gseq,
            }
        }),
    )
    .await;
    assert!(res_acc["error"].is_null(), "resume failed: {res_acc}");
    drop(ws_res);
    let mut ws_res = ws_res2;
    while let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout(Duration::from_millis(120), ws_res.next()).await {
        res_notifs.push(serde_json::from_str(&t).unwrap());
    }
    assert!(
        !res_notifs.iter().any(|n| n["method"] == "stream.snapshot"),
        "retired live blocks must not replay on post-turn resume: {res_notifs:?}"
    );
    drop(ws_res);

    // 2. vanilla_classic：不强制 rationale，真实 write + permission reject 不写盘
    let (mut ws_vc, sid_vc) = init_and_sub(&harness, &token, "inst-tools-vc", &ws_str, "vanilla_classic").await;
    harness.model.push_events(
        vec![
            ModelEvent::ToolCall {
                call_id: CallId::new("c_vc_read"),
                name: "read".to_owned(),
                input: json!({"path": "hello.txt"}),
            },
            ModelEvent::Finished { finish_reason: "tool_calls".to_owned(), native_finish_reason: None },
        ],
        Duration::from_millis(10),
    );
    harness.model.push_events(
        vec![
            ModelEvent::ToolCall {
                call_id: CallId::new("c_vc_write_rej"),
                name: "write".to_owned(),
                input: json!({"path": "should_not_exist.txt", "content": "nope"}),
            },
            ModelEvent::Finished { finish_reason: "tool_calls".to_owned(), native_finish_reason: None },
        ],
        Duration::from_millis(10),
    );
    harness.model.push_text(&["vc-done"]);

    let _ = harness.model.take_requests();
    let _ = rpc_call(
        &mut ws_vc,
        "ts-vc",
        "turn.send",
        json!({
            "session_id": sid_vc,
            "content": [{"type": "text", "text": "vanilla tools"}],
            "delivery": "queue",
            "command": cmd_env("cmd-ts-vc"),
        }),
    )
    .await;

    loop {
        let msg = tokio::time::timeout(Duration::from_secs(30), ws_vc.next()).await.unwrap().unwrap().unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event" && v["params"]["type"] == "permission.requested" {
            let pid = v["params"]["data"]["permission_id"].as_str().unwrap();
            let req = json!({
                "jsonrpc": "2.0",
                "id": "perm-rej",
                "method": "permission.reply",
                "params": {
                    "permission_id": pid,
                    "decision": "reject",
                    "command": cmd_env("cmd-perm-rej"),
                }
            });
            ws_vc.send(Message::Text(req.to_string().into())).await.unwrap();
        } else if v["method"] == "event"
            && v["params"]["type"] == "message.finalized"
            && v["params"]["data"]["role"] == "assistant"
        {
            break;
        }
    }
    assert!(!ws_dir.path().join("should_not_exist.txt").exists(), "rejected write must not create file");
    let reqs_vc = serde_json::to_string(&harness.model.take_requests()).unwrap();
    assert!(reqs_vc.contains("line2-beta"), "vanilla read without rationale should succeed");
    assert!(reqs_vc.contains("PERMISSION_DENIED"), "rejected write should return PERMISSION_DENIED");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w11_interrupt_stale_run_and_command_idempotency() {
    let harness = TestServer::start(None).await;
    let token = harness.pair_web("int-device");
    let (mut ws, sid) = init_and_sub(&harness, &token, "inst-int", "ws-int", "vanilla_classic").await;

    let (sc1, _) = rpc_call(
        &mut ws,
        "sc-i1",
        "session.create",
        json!({
            "workspace_id": "ws-idem",
            "title": "Idem",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env("cmd-idem-sc"),
        }),
    )
    .await;
    let (sc2, _) = rpc_call(
        &mut ws,
        "sc-i2",
        "session.create",
        json!({
            "workspace_id": "ws-idem",
            "title": "Idem",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env("cmd-idem-sc"),
        }),
    )
    .await;
    assert_eq!(sc1["result"], sc2["result"], "session.create retry must replay acceptance");

    let slow_chunks: Vec<ModelEvent> = (0..40).map(|i| ModelEvent::TextDelta { text: format!("part-{i} ") }).collect();
    harness.model.push_events(slow_chunks, Duration::from_millis(60));
    let (ts1, n1) = rpc_call(
        &mut ws,
        "ts-a1",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "Slow turn"}],
            "delivery": "queue",
            "command": cmd_env("cmd-turn-slow"),
        }),
    )
    .await;
    let (ts2, n2) = rpc_call(
        &mut ws,
        "ts-a2",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "Slow turn"}],
            "delivery": "queue",
            "command": cmd_env("cmd-turn-slow"),
        }),
    )
    .await;
    assert_eq!(ts1["result"], ts2["result"], "turn.send retry must replay acceptance");

    let mut pre_buf: Vec<Value> = n1.into_iter().chain(n2).collect();
    let mut run_a = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        let v = if !pre_buf.is_empty() {
            pre_buf.remove(0)
        } else {
            let msg = tokio::time::timeout_at(deadline, ws.next()).await.unwrap().unwrap().unwrap();
            let Message::Text(t) = msg else { continue };
            serde_json::from_str(&t).unwrap()
        };
        if v["method"] == "event" && v["params"]["type"] == "run.started" {
            run_a = v["params"]["run_id"].as_str().unwrap().to_owned();
            break;
        }
    }
    assert!(!run_a.is_empty(), "expected run.started for run_a");

    let (int1, _) = rpc_call(
        &mut ws,
        "int-1",
        "turn.interrupt",
        json!({
            "session_id": sid,
            "run_id": run_a,
            "command": cmd_env("cmd-int-a"),
        }),
    )
    .await;
    assert_eq!(int1["result"]["status"], json!("requested"));
    let (int2, _) = rpc_call(
        &mut ws,
        "int-2",
        "turn.interrupt",
        json!({
            "session_id": sid,
            "run_id": run_a,
            "command": cmd_env("cmd-int-a"),
        }),
    )
    .await;
    assert_eq!(int1["result"], int2["result"], "turn.interrupt retry must replay acceptance");
    let _ = collect_until_finalized(&mut ws, false).await;

    let slow_b: Vec<ModelEvent> = vec![
        ModelEvent::TextDelta { text: "runB-".to_owned() },
        ModelEvent::TextDelta { text: "ok".to_owned() },
        ModelEvent::Finished { finish_reason: "stop".to_owned(), native_finish_reason: None },
    ];
    harness.model.push_events(slow_b, Duration::from_millis(80));
    let _ = rpc_call(
        &mut ws,
        "ts-b",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "Second turn"}],
            "delivery": "queue",
            "command": cmd_env("cmd-turn-b"),
        }),
    )
    .await;
    let (stale_int, _) = rpc_call(
        &mut ws,
        "int-stale",
        "turn.interrupt",
        json!({
            "session_id": sid,
            "run_id": run_a,
            "command": cmd_env("cmd-int-stale"),
        }),
    )
    .await;
    assert_eq!(stale_int["result"]["status"], json!("already_terminal"));
    let (ev_b, _) = collect_until_finalized(&mut ws, false).await;
    let fin_b = ev_b
        .iter()
        .rev()
        .find(|e| e["params"]["type"] == "message.finalized" && e["params"]["data"]["role"] == "assistant")
        .unwrap();
    assert_eq!(fin_b["params"]["data"]["finish"], json!("stop"));
    assert_eq!(fin_b["params"]["data"]["text"], json!("runB-ok"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w11_session_update_get_tiers_isolation_and_workspace_validation() {
    let harness = TestServer::start(None).await;
    let token = harness.pair_web("cfg-device");
    let (mut ws, sid_a) = init_and_sub(&harness, &token, "inst-cfg", "ws-proj-a", "vanilla_classic").await;

    let (bad_ws, _) = rpc_call(
        &mut ws,
        "sc-bad1",
        "session.create",
        json!({
            "workspace_id": "../escape-outside",
            "title": "Bad",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env("cmd-sc-bad1"),
        }),
    )
    .await;
    assert!(!bad_ws["error"].is_null(), "traversal workspace_id must fail");

    let regular_file = tempfile::NamedTempFile::new().unwrap();
    let (bad_ws2, _) = rpc_call(
        &mut ws,
        "sc-bad2",
        "session.create",
        json!({
            "workspace_id": regular_file.path().to_string_lossy(),
            "title": "FileNotDir",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env("cmd-sc-bad2"),
        }),
    )
    .await;
    assert!(!bad_ws2["error"].is_null(), "non-directory explicit workspace path must fail");

    let (sc_b, _) = rpc_call(
        &mut ws,
        "sc-b",
        "session.create",
        json!({
            "workspace_id": "ws-proj-b",
            "title": "Project B",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_env("cmd-sc-projb"),
        }),
    )
    .await;
    let sid_b = sc_b["result"]["session_id"].as_str().unwrap().to_owned();

    for (idx, (tier, exp_model)) in
        [("low", "model-low"), ("med", "model-a"), ("high", "model-b"), ("xhigh", "model-xhigh")].iter().enumerate()
    {
        let _ = harness.model.take_requests();
        harness.model.push_text(&[tier]);
        let _ = rpc_call(
            &mut ws,
            &format!("t-tier-{idx}"),
            "turn.send",
            json!({
                "session_id": sid_a,
                "content": [{"type": "text", "text": format!("msg-{tier}")}],
                "delivery": "queue",
                "tier_override": tier,
                "command": cmd_env(&format!("cmd-t-tier-{idx}")),
            }),
        )
        .await;
        let _ = collect_until_finalized(&mut ws, false).await;
        let reqs = harness.model.take_requests();
        assert_eq!(reqs.last().unwrap().model_id, *exp_model, "tier {tier} routed to wrong model");
    }

    let (tset_p, _) = rpc_call(
        &mut ws,
        "ts-pa",
        "tier.set",
        json!({
            "scope": "project",
            "owner_id": "ws-proj-a",
            "tier": "high",
            "primary": {
                "provider_id": "fake",
                "model_id": "model-xhigh",
                "default_thinking": "xhigh"
            },
            "command": cmd_env("cmd-tier-proja"),
        }),
    )
    .await;
    assert!(tset_p["error"].is_null());

    let _ = harness.model.take_requests();
    harness.model.push_text(&["rebound-high"]);
    let _ = rpc_call(
        &mut ws,
        "t-rebound",
        "turn.send",
        json!({
            "session_id": sid_a,
            "content": [{"type": "text", "text": "after project high rebind"}],
            "delivery": "queue",
            "tier_override": "high",
            "command": cmd_env("cmd-t-rebound"),
        }),
    )
    .await;
    let _ = collect_until_finalized(&mut ws, false).await;
    assert_eq!(harness.model.take_requests().last().unwrap().model_id, "model-xhigh");

    let mut ws_b = harness.connect_ws(&token).await;
    let _ = rpc_call(
        &mut ws_b,
        "init-b",
        "initialize",
        json!({
            "client": {"name": "b", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-b"
        }),
    )
    .await;
    let (sub_b, _) = rpc_call(
        &mut ws_b,
        "sub-b",
        "event.subscribe",
        json!({"session_ids": [sid_b], "include_global": false, "mode": "baseline"}),
    )
    .await;
    assert!(sub_b["error"].is_null(), "sub-b failed: {sub_b}");
    let _ = harness.model.take_requests();
    harness.model.push_text(&["projb-high"]);
    let _ = rpc_call(
        &mut ws_b,
        "t-projb",
        "turn.send",
        json!({
            "session_id": sid_b,
            "content": [{"type": "text", "text": "projb high"}],
            "delivery": "queue",
            "tier_override": "high",
            "command": cmd_env("cmd-t-projb"),
        }),
    )
    .await;
    let _ = collect_until_finalized(&mut ws_b, false).await;
    assert_eq!(harness.model.take_requests().last().unwrap().model_id, "model-b");

    let (get_sum, _) =
        rpc_call(&mut ws, "sg-sum", "session.get", json!({"session_id": sid_a, "include": "summary"})).await;
    let cur_seq = get_sum["result"]["view_revision"].as_str().unwrap().to_owned();

    let (get_tl, _) =
        rpc_call(&mut ws, "sg-tl", "session.get", json!({"session_id": sid_a, "include": "timeline", "limit": 50}))
            .await;
    assert!(get_tl["result"]["messages"].as_array().unwrap().len() >= 4);

    let (get_tower, _) =
        rpc_call(&mut ws, "sg-tw", "session.get", json!({"session_id": sid_a, "include": "tower"})).await;
    assert!(get_tower["error"].is_null());
    assert!(get_tower["result"]["tower_summary"]["epoch_id"].is_string());

    let (upd_stale, _) = rpc_call(
        &mut ws,
        "su-stale",
        "session.update",
        json!({
            "session_id": sid_a,
            "expected_seq": "1",
            "patch": {"title": "Stale"},
            "command": cmd_env("cmd-su-stale"),
        }),
    )
    .await;
    assert_eq!(upd_stale["error"]["code"], json!(-32005));

    let (upd_unsup, _) = rpc_call(
        &mut ws,
        "su-unsup",
        "session.update",
        json!({
            "session_id": sid_a,
            "expected_seq": cur_seq,
            "patch": {"unsupported_knob": 42},
            "command": cmd_env("cmd-su-unsup"),
        }),
    )
    .await;
    assert_eq!(upd_unsup["error"]["code"], json!(-32019));

    let (upd_ok, _) = rpc_call(
        &mut ws,
        "su-ok",
        "session.update",
        json!({
            "session_id": sid_a,
            "expected_seq": cur_seq,
            "patch": {"title": "Renamed A"},
            "command": cmd_env("cmd-su-ok"),
        }),
    )
    .await;
    assert!(upd_ok["error"].is_null());
    let (upd_retry, _) = rpc_call(
        &mut ws,
        "su-ok-2",
        "session.update",
        json!({
            "session_id": sid_a,
            "expected_seq": cur_seq,
            "patch": {"title": "Renamed A"},
            "command": cmd_env("cmd-su-ok"),
        }),
    )
    .await;
    assert_eq!(upd_ok["result"], upd_retry["result"]);
}

// W17: 完整 RPC -> runtime -> backend 契约；快照和断线投影一起验证。
// W17: Exercise RPC -> runtime -> backend, including snapshots and reconnect projections.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_three_way_revert_squash_prefix_snapshots_and_reconnect() {
    let harness = TestServer::start(None).await;
    let dir = tempfile::tempdir().unwrap();
    let token = harness.pair_web("w17");
    let (mut ws, sid) = init_and_sub(&harness, &token, "w17", dir.path().to_str().unwrap(), "ultra_saver").await;
    let mut commands = 0;
    async fn turn(h: &TestServer, ws: &mut WsConn, sid: &str, n: usize, write: Option<&str>) {
        if let Some(value) = write {
            h.model.push_events(vec![ModelEvent::ToolCall {
                call_id:CallId::new(format!("w17-{n}")),name:"run_code".into(),
                input:json!({"code":format!("return await h.write('state.txt', '{}\\n', {{force:true}});",value),"rationale":"Write the requested snapshot for the rewind contract test"}),
            },ModelEvent::Finished{finish_reason:"tool_calls".into(),native_finish_reason:None}],Duration::from_millis(5));
        }
        h.model.push_text(&[&format!("done-{n}")]);
        let (resp,_) = rpc_call(ws,"send","turn.send",json!({"session_id":sid,"content":[{"type":"text","text":format!("turn-{n}")}],"skip_prefetch":true,"command":cmd_env(&format!("w17-turn-{n}"))})).await;
        assert!(resp["error"].is_null(), "{resp}");
        collect_until_finalized(ws, true).await;
    }
    async fn tower(ws: &mut WsConn, sid: &str) -> Value {
        let (resp, _) = rpc_call(ws, "tower", "session.get", json!({"session_id":sid,"include":"tower"})).await;
        assert!(resp["error"].is_null(), "{resp}");
        resp["result"].clone()
    }
    turn(&harness, &mut ws, &sid, 1, Some("v1")).await;
    let first = tower(&mut ws, &sid).await;
    let cp = first["active_checkpoint_id"].clone();
    turn(&harness, &mut ws, &sid, 2, Some("v2")).await;
    for mode in ["context_only", "files_only", "both"] {
        commands += 1;
        let before = tower(&mut ws, &sid).await;
        let params = json!({"session_id":sid,"expected_seq":before["view_revision"],"target_checkpoint_id":cp,"mode":mode,"command":cmd_env(&format!("w17-revert-{commands}"))});
        let (resp, _) = rpc_call(&mut ws, "revert", "session.revert", params.clone()).await;
        assert!(resp["error"].is_null(), "{resp}");
        let (retry, _) = rpc_call(&mut ws, "retry", "session.revert", params).await;
        assert_eq!(resp["result"], retry["result"]);
        let expected = if mode == "context_only" { "v2\n" } else { "v1\n" };
        assert_eq!(std::fs::read_to_string(dir.path().join("state.txt")).unwrap(), expected);
        turn(&harness, &mut ws, &sid, 2 + commands, None).await;
        let requests = harness.model.take_requests();
        let last = requests.last().unwrap();
        let prefix = serde_json::to_string(&last.messages).unwrap();
        assert!(prefix.contains("turn-1"));
        if mode != "files_only" {
            assert!(!prefix.contains("turn-2"), "{prefix}");
        }
    }
    turn(&harness, &mut ws, &sid, 6, Some("v4")).await;
    let before = tower(&mut ws, &sid).await;
    let (bad,_)=rpc_call(&mut ws,"bad","session.revert",json!({"session_id":sid,"expected_seq":before["view_revision"],"target_checkpoint_id":"missing","mode":"both","command":cmd_env("w17-missing")})).await;
    assert_eq!(bad["error"]["code"], -32004);
    let (stale,_)=rpc_call(&mut ws,"stale","session.compact",json!({"session_id":sid,"expected_seq":"0","mode":"rewind_squash","target_checkpoint_id":cp,"command":cmd_env("w17-stale")})).await;
    assert_eq!(stale["error"]["code"], -32005);
    let (compact,_)=rpc_call(&mut ws,"compact","session.compact",json!({"session_id":sid,"expected_seq":before["view_revision"],"mode":"rewind_squash","target_checkpoint_id":cp,"command":cmd_env("w17-compact")})).await;
    assert!(compact["error"].is_null(), "{compact}");
    assert_eq!(compact["result"]["squash_outcome"]["outcome"], "executed");
    assert_eq!(std::fs::read_to_string(dir.path().join("state.txt")).unwrap(), "v4\n");
    turn(&harness, &mut ws, &sid, 7, None).await;
    let requests = harness.model.take_requests();
    let last = requests.last().unwrap();
    let prefix = serde_json::to_string(&last.messages).unwrap();
    assert!(prefix.contains("system_squash") && prefix.contains("state.txt") && prefix.contains("v4"), "{prefix}");
    assert!(prefix.contains("Write the requested snapshot for the rewind contract test"), "{prefix}");
    let online = tower(&mut ws, &sid).await;
    drop(ws);
    let mut ws = harness.connect_ws(&token).await;
    rpc_call(&mut ws,"init","initialize",json!({"client":{"name":"w17","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"client_instance_id":"w17-reconnect"})).await;
    let reconnected = tower(&mut ws, &sid).await;
    assert_eq!(online, reconnected);
    let (baseline, mut notes) = rpc_call(
        &mut ws,
        "sub",
        "event.subscribe",
        json!({"session_ids":[sid],"include_global":false,"mode":"baseline"}),
    )
    .await;
    assert!(baseline["error"].is_null());
    while !notes.iter().any(|n| n["method"] == "subscription.synced") {
        let next = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
        if let Message::Text(t) = next {
            notes.push(serde_json::from_str(&t).unwrap());
        }
    }
    let activations: Vec<_> = notes
        .iter()
        .filter(|n| n["method"] == "subscription.snapshot")
        .flat_map(|n| n["params"]["timeline"].as_array().unwrap().iter())
        .filter(|e| e["type"] == "context.activated")
        .collect();
    assert!(!activations.is_empty());
    assert!(activations.iter().all(|e| e["data"]["active_message_ids"].is_array()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w11_prefetch_note_extraction_restart_ids_and_queue_full() {
    let persistent_dir = tempfile::tempdir().unwrap();
    let ws_dir = persistent_dir.path().join("workspace");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("notes.txt"), "line1-ctx\nline2-ctx\nline3-ctx\n").unwrap();
    let ws_str = ws_dir.to_string_lossy().to_string();

    let (sid, run1_id) = {
        let h1 = TestServer::start_at(persistent_dir.path(), None).await;
        let token = h1.pair_web("persist-dev");
        let (mut ws, sid) = init_and_sub(&h1, &token, "inst-p1", &ws_str, "ultra_saver").await;

        let (patched, _) = rpc_call(
            &mut ws,
            "prefetch-on",
            "features.set",
            json!({
                "scope":"session", "id":sid, "patch":{"enable_prefetch":true},
                "command":cmd_env("cmd-prefetch-on"),
            }),
        )
        .await;
        assert!(patched["error"].is_null(), "features.set failed: {patched}");
        h1.model.push_prefetch(
            r#"{"action":"prefetch","slices":[{"path":"notes.txt","start_line":1,"end_line":2,"reason":"read header"}]}"#,
        );
        h1.model.push_text(&[
            "Final answer ",
            "<note kind=\"decision\" task_key=\"k1\" status=\"active\" evidence_seq=\"1\">Use real notes</note>",
            "<note kind=\"decision\" task_key=\"bad\" status=\"active\" evidence_seq=\"99999\">Invalid seq</note>",
        ]);

        let _ = h1.model.take_requests();
        let _ = rpc_call(
            &mut ws,
            "t-p1",
            "turn.send",
            json!({
                "session_id": sid,
                "content": [{"type": "text", "text": "Inspect notes.txt:1-2"}],
                "delivery": "queue",
                "command": cmd_env("cmd-p1"),
            }),
        )
        .await;

        let (evs, _) = collect_until_finalized(&mut ws, false).await;
        let pf_ev = evs.iter().find(|e| e["params"]["type"] == "prefetch.completed").expect("prefetch.completed");
        assert_eq!(pf_ev["params"]["data"]["action"], json!("prefetch"));
        let note_evs: Vec<&Value> = evs.iter().filter(|e| e["params"]["type"] == "note.recorded").collect();
        assert_eq!(note_evs.len(), 2, "expected both note records with verified vs unverified status");
        let verified = note_evs.iter().find(|n| n["params"]["data"]["content"] == json!("Use real notes")).unwrap();
        assert_eq!(verified["params"]["data"]["evidence_seq"], json!(1));
        assert_eq!(verified["params"]["data"]["status"], json!("active"));
        let unverified = note_evs.iter().find(|n| n["params"]["data"]["content"] == json!("Invalid seq")).unwrap();
        assert!(unverified["params"]["data"]["evidence_seq"].is_null());
        assert_eq!(unverified["params"]["data"]["status"], json!("active"));
        assert_eq!(unverified["params"]["data"]["evidence_status"], json!("unverified_evidence"));

        let fin = evs
            .iter()
            .rev()
            .find(|e| e["params"]["type"] == "message.finalized" && e["params"]["data"]["role"] == "assistant")
            .unwrap();
        assert_eq!(fin["params"]["data"]["note_diagnostics"].as_array().unwrap().len(), 1);
        assert_eq!(fin["params"]["data"]["text"], json!("Final answer"));
        let run1 = fin["params"]["run_id"].as_str().unwrap().to_owned();

        let main_req = h1.model.take_requests().into_iter().find(|r| r.run_id.as_str() != "prefetch").unwrap();
        assert!(
            !main_req.system_layers.join("\n").contains("line1-ctx"),
            "prefetch must not mutate cached system layers"
        );
        assert!(
            main_req.messages.iter().rev().take(2).any(|m| m.blocks.iter().any(|b| match b {
                harness_types::Block::PrefetchedContext { slices } =>
                    slices.iter().any(|s| s.verbatim_lines.contains("line1-ctx")),
                harness_types::Block::HarnessNote { source, text } =>
                    source == "harness_runtime" && text.contains("line1-ctx"),
                _ => false,
            })),
            "prefetched source belongs at the current user tail"
        );
        (sid, run1)
    };

    let h2 = TestServer::start_at(persistent_dir.path(), None).await;
    let token2 = h2.pair_web("persist-dev-2");
    let mut ws2 = h2.connect_ws(&token2).await;
    let _ = rpc_call(
        &mut ws2,
        "init-p2",
        "initialize",
        json!({
            "client": {"name": "p2", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-p2"
        }),
    )
    .await;
    let (sub_p2, _) = rpc_call(
        &mut ws2,
        "sub-p2",
        "event.subscribe",
        json!({"session_ids": [sid], "include_global": false, "mode": "baseline"}),
    )
    .await;
    assert!(sub_p2["error"].is_null(), "sub-p2 failed: {sub_p2}");

    h2.model.push_text(&["after-restart"]);
    let _ = rpc_call(
        &mut ws2,
        "t-p2",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "Turn after restart"}],
            "delivery": "queue",
            "command": cmd_env("cmd-p2"),
        }),
    )
    .await;
    let (evs2, _) = collect_until_finalized(&mut ws2, false).await;
    let fin2 = evs2
        .iter()
        .rev()
        .find(|e| e["params"]["type"] == "message.finalized" && e["params"]["data"]["role"] == "assistant")
        .unwrap();
    let run2_id = fin2["params"]["run_id"].as_str().unwrap().to_owned();
    assert_ne!(run1_id, run2_id, "run_id must not be reused after restart");
    assert!(run2_id.ends_with("-run-2"), "expected monotonic run seq after restart, got {run2_id}");
    assert_eq!(fin2["params"]["data"]["text"], json!("after-restart"));

    // Item 10: QueueFull terminal state (block turn 0, flood >64 queued turns -> input.cancelled)
    let (mut ws_qf, sid_qf) = init_and_sub(&h2, &token2, "inst-qf", "ws-qf", "vanilla_classic").await;
    let blocker: Vec<ModelEvent> = (0..50).map(|_| ModelEvent::TextDelta { text: "x".to_owned() }).collect();
    h2.model.push_events(blocker, Duration::from_millis(50));
    let _ = rpc_call(
        &mut ws_qf,
        "qf-head",
        "turn.send",
        json!({
            "session_id": sid_qf,
            "content": [{"type": "text", "text": "blocker"}],
            "delivery": "queue",
            "command": cmd_env("cmd-qf-head"),
        }),
    )
    .await;
    // Wait for turn 0 run.started so blocker is actively held by SessionActor
    let wait_start = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < wait_start {
        let msg = tokio::time::timeout(Duration::from_secs(30), ws_qf.next()).await.unwrap().unwrap().unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event" && v["params"]["type"] == "run.started" {
            break;
        }
    }
    for i in 0..68 {
        let req = json!({
            "jsonrpc": "2.0",
            "id": format!("qf-{i}"),
            "method": "turn.send",
            "params": {
                "session_id": sid_qf,
                "content": [{"type": "text", "text": format!("flood-{i}")}],
                "delivery": "queue",
                "command": cmd_env(&format!("cmd-qf-{i}")),
            }
        });
        ws_qf.send(Message::Text(req.to_string().into())).await.unwrap();
    }
    let mut saw_cancelled = false;
    let qf_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < qf_deadline {
        if let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout(Duration::from_millis(800), ws_qf.next()).await {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["method"] == "event" && v["params"]["type"] == "input.cancelled" {
                saw_cancelled = true;
                break;
            }
        } else {
            break;
        }
    }
    assert!(saw_cancelled, "overflowed QueueFull turn must emit terminal input.cancelled");
    let _ = ws_qf.close(None).await;
    let _ = ws2.close(None).await;
    drop(ws_qf);
    drop(ws2);
    drop(h2);
    for _ in 0..20 {
        if persistent_dir.path().join("data/database.sqlite").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if std::fs::remove_dir_all(persistent_dir.path()).is_ok() {
            break;
        }
    }
    let _ = persistent_dir.close();
}
