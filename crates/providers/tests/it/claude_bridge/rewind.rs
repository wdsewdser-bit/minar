//! Going back to an earlier answer, and removing the thinking at the end of a transcript.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use harness_providers::claude_bridge::{
    compute_claude_project_slug, default_claude_bridge_script, resolve_claude_transcript_path, resolve_node_bin,
    ClaudeBridge, ClaudeBridgeConfig, ClaudeBridgeRunner, SystemClaudeBridgeRunner,
};
use harness_types::{BackendEvent, ModelEvent, ProviderError, ThinkingLevel};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::scripted_bridge::{
    accept, answer_init, bridge_config, drain, finish_turn, next_item, rewind_to, write_rewind_transcript,
    ScriptedBridge,
};
use crate::support::temp_dir::TempDir;

#[tokio::test]
async fn cross_turn_continuation_rewind_to_and_idle_tail_strip_with_cache_degradation() {
    let tmp = TempDir::new();
    let claude_cfg = tmp.join("claude_cfg");
    let ws_dir = tmp.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let slug = compute_claude_project_slug(&ws_dir);
    let proj_dir = claude_cfg.join("projects").join(slug);
    std::fs::create_dir_all(&proj_dir).unwrap();
    let transcript_file = proj_dir.join("cs-live-1.jsonl");
    write_rewind_transcript(&transcript_file, "cs-live-1", "uuid-turn-1");

    let turn_no = Arc::new(AtomicUsize::new(0));
    let turn_no_cb = Arc::clone(&turn_no);
    let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| {
        let id = req["id"].clone();
        let op = req["op"].as_str().unwrap_or("");
        match op {
            "initialize" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": {
                        "state": "Idle",
                        "preferred_transport": "sdk",
                        "capabilities": { "rewind_available": true, "can_tail_strip_thinking": true },
                        "selfcheck": {
                            "sdk": { "available": true, "resume_session_at_supported": true },
                            "cli": { "available": true, "version": "2.1.319", "resume_session_at_supported": true },
                            "rewind_available": true,
                            "preferred_transport": "sdk",
                            "can_tail_strip_thinking": true,
                            "warnings": []
                        }
                    }
                }));
            }
            "send_turn" | "rewind" => {
                let n = turn_no_cb.fetch_add(1, Ordering::SeqCst) + 1;
                let anchor = format!("uuid-turn-{n}");
                let csid = if req["params"]["prompt"] == "other session" { "cs-live-2" } else { "cs-live-1" };
                emit(
                    json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": format!("t-{n}") } }),
                );
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }),
                );
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": csid, "uuid": anchor,
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": format!("reply-{n}") }] }
                }}));
                // Turn 3 simulates a partial cache miss. Turn 4 belongs to a different session.
                let cache_check = if n == 3 {
                    json!({ "degrade": true, "reason": "partial cache_read dropped below threshold" })
                } else {
                    Value::Null
                };
                let guard = match n {
                    3 => json!({ "strikes": 1, "cooldown_turns_remaining": 3 }),
                    5..=6 => json!({ "strikes": 1, "cooldown_turns_remaining": 7 - n }),
                    _ => Value::Null,
                };
                if n == 7 {
                    // A new parser handles this turn. The warning alone must clear the session marker.
                    emit(json!({ "type": "event", "event": "warning", "data": {
                        "code": "TAIL_STRIP_RESTORED", "message": "cooldown elapsed"
                    }}));
                }
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": csid, "safe_rewind_anchor": anchor, "is_error": false,
                    "cache_check": cache_check, "tail_strip_guard": guard,
                    "usage": { "resultUsage": { "input": 4, "cache_read": 9000, "cache_write": 600, "output": 5 } }
                }}));
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }),
                );
            }
            "strip_tail" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": { "changed": true, "strippedBlocks": 1, "droppedEntries": 1 }
                }));
            }
            "shutdown" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "state": "Closed" } }));
            }
            _ => {}
        }
    })));

    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    cfg.claude_config_dir = Some(claude_cfg);
    let bridge = ClaudeBridge::with_runner(cfg, Arc::clone(&runner) as Arc<dyn ClaudeBridgeRunner>);

    // Turn 1
    let mut s1 = bridge
        .run_turn(
            "sess-1",
            "run-1",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "remember ORANGE",
            None,
            ThinkingLevel::Medium,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut events1 = Vec::new();
    while let Some(item) = next_item(&mut s1).await {
        events1.push(item.unwrap());
    }
    assert_eq!(bridge.claude_session_id("sess-1").as_deref(), Some("cs-live-1"));
    assert_eq!(bridge.session_safe_rewind_anchor("sess-1").as_deref(), Some("uuid-turn-1"));

    // Turn 2: cross-turn continuation must send session_id="cs-live-1"
    let mut s2 = bridge
        .run_turn(
            "sess-1",
            "run-2",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "remember NOISE",
            None,
            ThinkingLevel::Medium,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(item) = next_item(&mut s2).await {
        item.unwrap();
    }

    // Only an answer that is in the transcript is a place to go back to.
    assert!(bridge.validate_transcript_rewind("cs-live-1", &ws_dir, "nonexistent-uuid").is_err());
    bridge.validate_transcript_rewind("cs-live-1", &ws_dir, "uuid-turn-1").unwrap();

    // Turn 3: executes rewind + triggers cache-miss tail-strip degradation
    let mut s3 = bridge
        .run_turn_with_options(
            "sess-1",
            "run-3",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "what is codeword?",
            rewind_to("uuid-turn-1", "Turn1 summary"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut saw_cache_warn = false;
    while let Some(item) = next_item(&mut s3).await {
        if let Ok(BackendEvent::Warning { message }) = item {
            if message.contains("TAIL_STRIP_CACHE_MISS_DEGRADED") {
                saw_cache_warn = true;
            }
        }
    }
    assert!(saw_cache_warn, "must emit warning when post-strip cache misses");
    let degraded = bridge.session_capabilities("sess-1");
    assert!(!degraded.can_tail_strip_thinking);
    assert!(degraded.thinking_counts_in_later_input);
    let startup = bridge.capabilities();
    assert!(startup.can_tail_strip_thinking);
    assert!(!startup.thinking_counts_in_later_input);

    let other_file = proj_dir.join("cs-live-2.jsonl");
    std::fs::write(&other_file, "{}\n").unwrap();
    let mut other = bridge
        .run_turn(
            "sess-2",
            "other-run",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec![],
            "other session",
            None,
            ThinkingLevel::Medium,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(item) = next_item(&mut other).await {
        item.unwrap();
    }
    let healthy = bridge.session_capabilities("sess-2");
    assert!(healthy.can_tail_strip_thinking);
    assert!(!healthy.thinking_counts_in_later_input);
    let strip_count = || runner.recorded_rpcs.lock().unwrap().iter().filter(|rpc| rpc["op"] == "strip_tail").count();
    let before_retry = strip_count();
    for cooldown_turn in 1..=3 {
        let mut retry = bridge
            .run_turn(
                "sess-1",
                format!("retry-{cooldown_turn}"),
                "haiku",
                ws_dir.to_string_lossy().into_owned(),
                vec![],
                "after degradation",
                None,
                ThinkingLevel::Medium,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut saw_restored = false;
        while let Some(item) = next_item(&mut retry).await {
            if let BackendEvent::Warning { message } = item.unwrap() {
                saw_restored |= message.contains("TAIL_STRIP_RESTORED");
            }
        }
        let restored = cooldown_turn == 3;
        assert_eq!(saw_restored, restored);
        let caps = bridge.session_capabilities("sess-1");
        assert_eq!(caps.can_tail_strip_thinking, restored);
        assert_eq!(caps.thinking_counts_in_later_input, !restored);
        assert_eq!(strip_count(), before_retry + usize::from(restored));
    }

    let rpcs = runner.recorded_rpcs.lock().unwrap().clone();
    let send_t2 = rpcs.iter().filter(|r| r["op"] == "send_turn").nth(1).unwrap();
    assert_eq!(send_t2["params"]["session_id"], "cs-live-1");

    let rewind_rpc = rpcs.iter().find(|r| r["op"] == "rewind").expect("rewind rpc");
    assert_eq!(rewind_rpc["params"]["resume_session_at"], "uuid-turn-1");
    assert_eq!(rewind_rpc["params"]["session_id"], "cs-live-1");
    assert!(rewind_rpc["params"]["prompt"].as_str().unwrap().contains("[Rewind-Squash Summary]"));

    let strip_calls = rpcs.iter().filter(|r| r["op"] == "strip_tail").count();
    assert_eq!(strip_calls, 4, "one after each of the first two turns, one in the other session, one after the pause");
    let snapshots: Vec<_> = rpcs.iter().filter_map(|rpc| rpc["params"].get("tail_strip_guard")).collect();
    let remaining: Vec<_> = snapshots.iter().map(|guard| guard["cooldown_turns_remaining"].as_u64().unwrap()).collect();
    assert_eq!(remaining, [3, 2, 1]);

    bridge.close_session("sess-2");

    bridge.close_session("sess-1");
}

#[tokio::test]
async fn real_node_bridge_offline_strip_tail_rewrites_transcript_in_idle_state() {
    // Exercises the real W13a Node bridge (`bridge/claude/main.mjs`) offline for strip_tail and the self-check.
    let tmp = TempDir::new();
    let transcript = tmp.join("sess-offline.jsonl");
    let original = [
        json!({"type":"user","uuid":"u1","parentUuid":null,"message":{"role":"user","content":"hello"}}),
        json!({"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"role":"assistant","content":[{"type":"thinking","thinking":"secret thought","signature":"sig1"}]}}),
        json!({"type":"assistant","uuid":"a2","parentUuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"final"}]}}),
    ].iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    std::fs::write(&transcript, &original).unwrap();

    let bridge = ClaudeBridge::new(ClaudeBridgeConfig::default());
    let sc = bridge.startup_self_check().await;
    // Node + bridge/claude/main.mjs should run cleanly on this host.
    assert!(sc.can_tail_strip_thinking, "tail strip should pass the self-check: {sc:?}");

    assert!(sc.available, "node bridge should be available: {sc:?}");
    assert_eq!(sc.preferred_transport, "sdk", "needs the SDK of the bridge: run `npm ci` in bridge/claude; {sc:?}");
    assert!(sc.rewind_available);

    // Directly exercise the real Node process (bridge/claude/main.mjs):
    // initialize -> strip_tail (Idle) -> shutdown, and verify thinking block is removed + backup created.
    let node_bin = resolve_node_bin(None);
    let script = default_claude_bridge_script().expect("default_claude_bridge_script");
    let mut spawned =
        SystemClaudeBridgeRunner.spawn(&node_bin, &script, &tmp, &[]).expect("spawn real node claude bridge");
    let mut stdout_reader = BufReader::new(spawned.stdout);

    let send_rpc =
        |stdin: &mut Box<dyn Write + Send>, reader: &mut BufReader<Box<dyn Read + Send>>, req: Value| -> Value {
            let mut line = serde_json::to_string(&req).unwrap();
            line.push('\n');
            stdin.write_all(line.as_bytes()).unwrap();
            stdin.flush().unwrap();
            let req_id = req["id"].clone();
            loop {
                let mut resp_line = String::new();
                let n = reader.read_line(&mut resp_line).unwrap();
                assert!(n > 0, "unexpected EOF waiting for RPC response to {req}");
                let val: Value = serde_json::from_str(resp_line.trim()).unwrap();
                if val.get("id") == Some(&req_id) {
                    return val;
                }
            }
        };

    let init_resp = send_rpc(
        &mut spawned.stdin,
        &mut stdout_reader,
        json!({"id": 1, "op": "initialize", "params": {"cwd": tmp.to_string_lossy(), "session_id": "sess-offline", "enable_thinking_tail_strip": true}}),
    );
    assert_eq!(init_resp["ok"], true, "initialize ok: {init_resp}");

    let strip_resp = send_rpc(
        &mut spawned.stdin,
        &mut stdout_reader,
        json!({"id": 2, "op": "strip_tail", "params": {"transcript_path": transcript.to_string_lossy()}}),
    );
    assert_eq!(strip_resp["ok"], true, "strip_tail ok: {strip_resp}");
    assert_eq!(strip_resp["result"]["changed"], true);

    let shut_resp = send_rpc(&mut spawned.stdin, &mut stdout_reader, json!({"id": 3, "op": "shutdown", "params": {}}));
    assert_eq!(shut_resp["ok"], true, "shutdown ok: {shut_resp}");
    drop(spawned.stdin);
    (spawned.kill)();

    let content_after = std::fs::read_to_string(&transcript).unwrap();
    assert!(!content_after.contains("secret thought"), "thinking should be stripped: {content_after}");
    assert!(content_after.contains("final"), "final text must remain: {content_after}");
}

#[tokio::test]
async fn auto_strip_failure_diagnostics_and_success_event_precede_finished() {
    for fails in [false, true] {
        let tmp = TempDir::new();
        let root = tmp.join("config");
        let dir = root.join("projects").join(compute_claude_project_slug(&tmp));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cs-regression.jsonl"), "{}\n").unwrap();
        let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| match req["op"].as_str().unwrap_or("") {
            "initialize" => answer_init(req, emit),
            "send_turn" => {
                accept(req, emit);
                finish_turn(emit, "strip-anchor");
            }
            "strip_tail" => {
                if fails {
                    emit(json!({"type":"event","event":"warning","data":{
                        "code":"TAIL_STRIP_VERIFICATION_FAILED_RESTORED","message":"disk verification failed; restored backup"
                    }}));
                    emit(
                        json!({"type":"response","id":req["id"],"ok":false,"error":{"code":"STRIP_VERIFY","message":"verify failed"}}),
                    );
                } else {
                    emit(
                        json!({"type":"event","event":"tail_stripped","data":{"changed":true,"strippedBlocks":2,"droppedEntries":1}}),
                    );
                    accept(req, emit);
                }
            }
            _ => accept(req, emit),
        })));
        let mut cfg = bridge_config();
        cfg.auto_strip_tail_on_idle = true;
        cfg.claude_config_dir = Some(root);
        let bridge = ClaudeBridge::with_runner(cfg, runner);
        let items = drain(
            bridge
                .run_turn(
                    "strip",
                    "run",
                    "haiku",
                    tmp.to_string_lossy().into_owned(),
                    vec![],
                    "go",
                    None,
                    ThinkingLevel::Low,
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        let diagnostic = items.iter().position(|i| if fails {
            matches!(i, Ok(BackendEvent::Warning {message}) if message.contains("TAIL_STRIP_VERIFICATION_FAILED_RESTORED") && message.contains("restored backup"))
        } else { matches!(i, Ok(BackendEvent::StateChanged {state}) if state == "tail_stripped:2:1") }).expect("strip event was lost");
        let finished =
            items.iter().position(|i| matches!(i, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))).unwrap();
        assert!(diagnostic < finished);
        bridge.close_session("strip");
    }
}

#[tokio::test]
async fn hard_cancel_discards_old_whitelist_and_rebuilt_process_rejects_stale_anchor() {
    let runner = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        if req["op"] == "initialize" {
            answer_init(req, emit);
            return;
        }
        accept(req, emit);
        if req["op"] == "send_turn" {
            if req["params"]["prompt"] == "hang" {
                emit(json!({"type":"event","event":"stream_message","data":{
                    "type":"assistant","session_id":"cs-regression","uuid":"middle-anchor",
                    "message":{"content":[{"type":"text","text":"before tool"}]}
                }}));
                emit(json!({"type":"event","event":"stream_message","data":{
                    "type":"assistant","uuid":"open-tool-anchor",
                    "message":{"content":[{"type":"tool_use","id":"tu","name":"read","input":{}}]}
                }}));
            } else {
                finish_turn(emit, "fresh-anchor");
            }
        }
    })));
    let bridge = ClaudeBridge::with_runner(bridge_config(), runner.clone());
    let mut stream = bridge
        .run_turn(
            "hard-cancel",
            "old",
            "haiku",
            ".",
            vec![],
            "hang",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(item) = next_item(&mut stream).await {
            if matches!(item, Ok(BackendEvent::Model(ModelEvent::ToolCall { .. }))) {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(bridge.session_observed_anchors("hard-cancel"), vec!["middle-anchor"]);
    assert!(bridge.signal_session_cancel("hard-cancel"));
    assert!(bridge.signal_session_cancel("hard-cancel"));
    assert!(drain(stream).await.iter().any(|i| matches!(i, Err(ProviderError::Cancelled))));
    assert!(bridge.session_observed_anchors("hard-cancel").is_empty());
    assert_eq!(bridge.session_safe_rewind_anchor("hard-cancel"), None);
    drain(
        bridge
            .run_turn(
                "hard-cancel",
                "new",
                "haiku",
                ".",
                vec![],
                "fresh",
                None,
                ThinkingLevel::Low,
                CancellationToken::new(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(bridge.session_observed_anchors("hard-cancel"), vec!["fresh-anchor"]);
    assert_eq!(runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").count(), 2);
    bridge.close_session("hard-cancel");
}

#[tokio::test]
async fn a_rewind_passed_with_a_turn_survives_the_loss_of_the_bridge_process() {
    // Test both loss detected at the next start and prior background fault cleanup.
    for background_cleanup in [false, true] {
        let (release, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(wait);
        let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| {
            if req["op"] == "initialize" {
                answer_init(req, emit);
                return;
            }
            accept(req, emit);
            if req["op"] == "send_turn" || req["op"] == "rewind" {
                if req["params"]["prompt"] == "fail after reservation" {
                    wait.lock().unwrap().recv().unwrap();
                    emit(json!({"type":"event","event":"error","data":{
                        "fatal":true,"code":"SDK_BROKEN","message":"process no longer usable"
                    }}));
                } else {
                    finish_turn(emit, "reserved-anchor");
                }
            }
        })));
        let tmp = TempDir::new();
        let mut config = bridge_config();
        config.claude_config_dir = Some(tmp.to_path_buf());
        let cwd = std::env::current_dir().unwrap();
        let transcript =
            resolve_claude_transcript_path("cs-regression", &cwd, config.claude_config_dir.as_deref()).unwrap();
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        write_rewind_transcript(&transcript, "cs-regression", "reserved-anchor");
        let bridge = ClaudeBridge::with_runner(config, runner.clone());
        drain(
            bridge
                .run_turn(
                    "reserved",
                    "seed",
                    "haiku",
                    cwd.to_string_lossy().into_owned(),
                    vec![],
                    "seed",
                    None,
                    ThinkingLevel::Low,
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        let fault_stream = if background_cleanup {
            Some(
                bridge
                    .run_turn(
                        "reserved",
                        "fault",
                        "haiku",
                        cwd.to_string_lossy().into_owned(),
                        vec![],
                        "fail after reservation",
                        None,
                        ThinkingLevel::Low,
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        if let Some(stream) = fault_stream {
            release.send(()).unwrap();
            assert!(drain(stream).await.iter().any(Result::is_err));
        } else {
            runner.stdout_control.lock().unwrap().as_ref().unwrap().send(Vec::new()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while !bridge.session_observed_anchors("reserved").is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
        }
        let before = runner.recorded_rpcs.lock().unwrap().len();
        let mut options = rewind_to("reserved-anchor", "accepted summary");
        options.restore_session_id = Some("cs-regression".to_owned());
        let result = bridge
            .run_turn_with_options(
                "reserved",
                "rewind-after-loss",
                "haiku",
                cwd.to_string_lossy().into_owned(),
                vec![],
                "next",
                options,
                CancellationToken::new(),
            )
            .await;
        let events = drain(result.unwrap()).await;
        assert!(events.iter().all(Result::is_ok));
        assert!(!events
            .iter()
            .any(|e| matches!(e,Ok(BackendEvent::Warning{message}) if message.contains("REWIND_RECOVERED"))));
        let calls = runner.recorded_rpcs.lock().unwrap()[before..].to_vec();
        let init = calls.iter().find(|r| r["op"] == "initialize").unwrap();
        assert_eq!(init["params"]["session_id"], "cs-regression");
        let resumed = calls.iter().find(|r| r["op"] == "rewind").unwrap();
        assert_eq!(resumed["params"]["resume_session_at"], "reserved-anchor");
        assert_eq!(resumed["params"]["transcript_path"], json!(transcript));
        assert!(resumed["params"]["prompt"].as_str().unwrap().contains("accepted summary"));
        assert!(!init["params"]["system_prompt"].as_str().unwrap_or("").contains("accepted summary"));
        assert!(!calls.iter().any(|r| r["op"] == "send_turn"));
        // The next turn continues after recovery.
        drain(
            bridge
                .run_turn(
                    "reserved",
                    "explicit",
                    "haiku",
                    cwd.to_string_lossy().into_owned(),
                    vec![],
                    "continue normally",
                    None,
                    ThinkingLevel::Low,
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        bridge.close_session("reserved");
    }
}
