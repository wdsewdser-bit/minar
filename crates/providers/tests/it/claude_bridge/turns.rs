//! What a turn sends to the bridge and what it keeps for the next one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_providers::claude_bridge::{
    resolve_claude_transcript_path, ClaudeBridge, ClaudeBridgeConfig, ClaudeBridgeRunner, ClaudeContextHandoff,
    ClaudeStreamParser, ClaudeTurnOptions,
};
use harness_types::{BackendEvent, ModelEvent, ProviderError, ThinkingLevel};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::scripted_bridge::{
    accept, answer_init, bridge_config, drain, finish_turn, next_item, options_with_tools, HotRunner, ScriptedBridge,
};
use crate::support::temp_dir::TempDir;

#[tokio::test]
async fn interactive_channel_does_not_resume_an_sdk_native_reference() {
    use harness_providers::ClaudeChannel;
    let runner = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        let id = &req["id"];
        match req["op"].as_str() {
            Some("initialize") => emit(json!({"type":"response","id":id,"ok":true,"result":{
                "preferred_transport":"sdk","selfcheck":{"sdk":{"available":true,"resume_session_at_supported":true}}
            }})),
            Some("send_turn") => {
                emit(json!({"type":"response","id":id,"ok":true,"result":{"accepted":true}}));
                emit(
                    json!({"type":"event","event":"turn_completed","data":{"session_id":"old-sdk-reference","is_error":false}}),
                );
                emit(json!({"type":"event","event":"state_changed","data":{"from":"Draining","to":"Idle"}}));
            }
            _ => emit(json!({"type":"response","id":id,"ok":true,"result":{}})),
        }
    })));
    let bridge = ClaudeBridge::with_runner(
        ClaudeBridgeConfig {
            bridge_script: Some(PathBuf::from("fake_main.mjs")),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        },
        runner.clone(),
    );
    let mut first = bridge
        .run_turn(
            "session",
            "first",
            "claude-haiku-5-5",
            ".",
            vec![],
            "hello",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(frame) = std::future::poll_fn(|cx| first.as_mut().poll_next(cx)).await {
        assert!(frame.is_ok(), "unexpected fake stream error: {frame:?}");
    }
    assert_eq!(bridge.claude_session_id("session").as_deref(), Some("old-sdk-reference"));
    bridge.set_channel(ClaudeChannel::InteractiveCli);
    let second = bridge
        .run_turn(
            "session",
            "second",
            "claude-haiku-5-5",
            ".",
            vec![],
            "hello",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(second, Err(ProviderError::CapabilityUnsupported{capability}) if capability.contains("another Claude profile"))
    );
    assert_eq!(runner.spawn_env.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn usage_refresh_runs_in_background_and_is_single_flight() {
    // The bridge never answers the usage request: nobody may wait for it, and repeated calls send one request.
    let runner = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        let id = &req["id"];
        match req["op"].as_str() {
            Some("initialize") => emit(json!({"type":"response","id":id,"ok":true,"result":{
                "preferred_transport":"sdk","selfcheck":{"sdk":{"available":true,"resume_session_at_supported":true}}
            }})),
            Some("send_turn") => {
                emit(json!({"type":"response","id":id,"ok":true,"result":{"accepted":true}}));
                emit(json!({"type":"event","event":"quota","data":{"stale":false,"observed_at_ms":100,"windows":[
                    {"id":"five_hour","used_percent":35.0,"reset_at_ms":200,"observed_at_ms":100,"source":"claude:usage"}]}}));
                emit(json!({"type":"event","event":"turn_completed","data":{"session_id":"native","is_error":false}}));
                emit(json!({"type":"event","event":"state_changed","data":{"from":"Draining","to":"Idle"}}));
            }
            Some("usage") => {}
            _ => emit(json!({"type":"response","id":id,"ok":true,"result":{}})),
        }
    })));
    let bridge = Arc::new(ClaudeBridge::with_runner(
        ClaudeBridgeConfig {
            bridge_script: Some(PathBuf::from("fake_main.mjs")),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        },
        runner.clone(),
    ));
    let mut turn = bridge
        .run_turn(
            "session",
            "first",
            "claude-haiku-5-5",
            ".",
            vec![],
            "hello",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(frame) = std::future::poll_fn(|cx| turn.as_mut().poll_next(cx)).await {
        assert!(frame.is_ok(), "unexpected fake stream error: {frame:?}");
    }
    drop(turn);
    let usage_calls = || runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "usage").count();
    assert_eq!(bridge.cached_usage()["windows"][0]["used_percent"], 35.0);

    let started = std::time::Instant::now();
    bridge.request_usage_refresh();
    bridge.request_usage_refresh();
    // The cache is readable at once, not after the 2s bridge timeout.
    assert_eq!(bridge.cached_usage()["stale"], false);
    assert!(started.elapsed() < std::time::Duration::from_secs(1), "{:?}", started.elapsed());
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while usage_calls() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background refresh reaches the bridge");
    bridge.request_usage_refresh();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(usage_calls(), 1, "an in-flight refresh must absorb later requests");

    // After the timeout the reading is kept but stale, and the next kick asks again.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while bridge.cached_usage()["stale"] != true {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed-out refresh marks the cache stale");
    assert_eq!(bridge.cached_usage()["windows"][0]["used_percent"], 35.0);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            bridge.request_usage_refresh();
            if usage_calls() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a finished refresh releases the single-flight slot");
}

// Resume after a restart with the stored claude_session_id

#[tokio::test]
async fn restored_claude_session_id_is_used_on_first_turn_after_restart() {
    let tmp = TempDir::new();
    let ws_dir = tmp.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();

    let runner = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        let id = req["id"].clone();
        match req["op"].as_str().unwrap_or("") {
            "initialize" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": {
                        "state": "Idle",
                        "preferred_transport": "cli",
                        "capabilities": { "rewind_available": true, "can_tail_strip_thinking": true },
                        "selfcheck": {
                            "sdk": { "available": true, "resume_session_at_supported": true },
                            "cli": { "available": true, "version": "2.1.319", "resume_session_at_supported": true },
                            "rewind_available": true,
                            "preferred_transport": "cli",
                            "can_tail_strip_thinking": true,
                            "warnings": []
                        }
                    }
                }));
            }
            "send_turn" => {
                emit(
                    json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t1" } }),
                );
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": "cs-restored-1", "uuid": "u-restored-1",
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "resumed" }] }
                }}));
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": "cs-restored-1", "safe_rewind_anchor": "u-restored-1", "is_error": false,
                    "usage": { "resultUsage": { "input": 4, "cache_read": 0, "cache_write": 0, "output": 1 } }
                }}));
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }),
                );
            }
            "strip_tail" => {
                emit(json!({
                    "type": "response", "id": id, "ok": true,
                    "result": { "changed": false, "strippedBlocks": 0, "droppedEntries": 0 }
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
    let bridge = ClaudeBridge::with_runner(cfg, Arc::clone(&runner) as Arc<dyn ClaudeBridgeRunner>);

    // A restarted process: the new bridge has no session in memory and only the stored claude_session_id.
    assert_eq!(bridge.claude_session_id("sess-restart"), None);
    let mut opts = ClaudeTurnOptions::with_thinking(ThinkingLevel::Medium);
    opts.restore_session_id = Some("cs-restored-1".to_owned());
    let mut stream = bridge
        .run_turn_with_options(
            "sess-restart",
            "run-1",
            "haiku",
            ws_dir.to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "follow up",
            opts,
            CancellationToken::new(),
        )
        .await
        .expect("turn after restart");
    while next_item(&mut stream).await.is_some() {}

    let inits: Vec<Value> =
        runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").cloned().collect();
    assert_eq!(inits.len(), 1, "one process init expected");
    assert_eq!(
        inits[0]["params"]["session_id"], "cs-restored-1",
        "restored claude_session_id must be passed to bridge initialize"
    );
    assert_eq!(bridge.claude_session_id("sess-restart").as_deref(), Some("cs-restored-1"));
}

#[test]
fn window_metering_replaces_snapshots_and_preserves_rejected_candidate() {
    use harness_providers::ClaudeStreamParser;
    for rejected in [false, true] {
        let mut parser = ClaudeStreamParser::new();
        let mut feed = |event: &str, data: Value| {
            parser
                .feed_value(&json!({"type":"event","event":event,"data":data}))
                .into_iter()
                .filter_map(|item| match item.ok()? {
                    BackendEvent::Model(ModelEvent::Usage { usage }) => {
                        Some((false, usage.input_tokens, usage.cache_read_tokens, usage.output_tokens))
                    }
                    BackendEvent::Model(ModelEvent::PartialUsage { usage }) => {
                        Some((true, usage.input_tokens, usage.cache_read_tokens, usage.output_tokens))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let start = |id: &str, input, read| {
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":id,
            "usage":{"input_tokens":input,"cache_read_input_tokens":read}}}})
        };
        let delta =
            |output| json!({"type":"stream_event","event":{"type":"message_delta","usage":{"output_tokens":output}}});
        assert!(feed("stream_message", start("old", 10, 20)).is_empty());
        assert_eq!(feed("stream_message", delta(6)), [(true, 10, 20, 6)]);
        assert!(feed(
            "stream_message",
            json!({"type":"assistant","message":{"id":"old","usage":{"input_tokens":10,"output_tokens":2}}})
        )
        .is_empty());
        assert_eq!(
            feed("window_usage", json!({"usage":{"input_tokens":10,"cache_read_input_tokens":20,"output_tokens":8}})),
            [(true, 10, 20, 8)]
        );
        let (extra_in, extra_read, extra_out) = if rejected { (2, 40, 1) } else { (0, 0, 0) };
        if rejected {
            assert_eq!(
                feed(
                    "window_usage",
                    json!({"rejected_candidate":true,"usage":{"input_tokens":2,"cache_read_input_tokens":40,"output_tokens":1}})
                ),
                [(true, 12, 60, 9)]
            );
        }
        assert!(feed("stream_message", start("new", 15, 30)).is_empty());
        assert_eq!(feed("stream_message", delta(7)), [(true, 25 + extra_in, 50 + extra_read, 15 + extra_out)]);
        assert_eq!(
            feed(
                "stream_message",
                json!({"type":"result","usage":{"input_tokens":25 + extra_in,"output_tokens":20 + extra_out},
            "harness_window_result_usage":{"input_tokens":15,"cache_read_input_tokens":30,"output_tokens":12}})
            ),
            [(rejected, 25 + extra_in, 50 + extra_read, 20 + extra_out)]
        );
    }
}

#[tokio::test]
async fn every_option_of_a_turn_reaches_the_bridge() {
    let runner = Arc::new(HotRunner(ScriptedBridge::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
        "initialize" => answer_init(req, emit),
        "send_turn" | "rewind" => {
            accept(req, emit);
            emit(json!({"type":"event","event":"warning","data":{"code":"TAIL_STRIP_RESTORED","message":""}}));
            finish_turn(emit, "anchor-1");
        }
        _ => accept(req, emit),
    }))));
    let home = TempDir::new();
    let config = ClaudeBridgeConfig {
        cli_executable: Some("claude-cli".into()),
        claude_config_dir: Some(home.to_path_buf()),
        ..bridge_config()
    };
    let bridge = ClaudeBridge::with_runner(config, runner.clone());
    let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}});
    let everything = ClaudeTurnOptions {
        image_content: vec![image.clone()],
        effort_levels: Some(vec![ThinkingLevel::Low, ThinkingLevel::High]),
        restore_session_id: Some("cs-regression".to_owned()),
        system_squash: Some("the old turns".to_owned()),
        streaming_input: false,
        poll_quota: true,
        cache_ttl_secs: Some(3600),
        context_handoff: Some(ClaudeContextHandoff(json!({"at":0.8}))),
        input_boundary_endpoint: Some("http://127.0.0.1:1/boundary".to_owned()),
        team_updates_endpoint: Some("http://127.0.0.1:1/team".to_owned()),
        team_resume: true,
        team_root: true,
        ..ClaudeTurnOptions::with_thinking(ThinkingLevel::High)
    };
    let everything = ClaudeTurnOptions { mcp_env: options_with_tools(Arc::default()).mcp_env, ..everything };
    let rewind = ClaudeTurnOptions {
        resume_session_at: Some("anchor-1".to_owned()),
        ..ClaudeTurnOptions::with_thinking(ThinkingLevel::Low)
    };
    for (run, options) in [("first", everything), ("second", rewind)] {
        let layers = vec!["layer one".to_owned(), "layer two".to_owned()];
        let turn = bridge.run_turn_with_options(
            "all",
            run,
            "claude-opus-5-5",
            ".",
            layers,
            "go",
            options,
            CancellationToken::new(),
        );
        let events = drain(turn.await.unwrap()).await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
    }
    let sent = runner.0.recorded_rpcs.lock().unwrap().clone();
    let params = |op: &str| sent.iter().find(|rpc| rpc["op"] == op).unwrap()["params"].clone();
    let (mut start, mut first) = (params("initialize"), params("send_turn"));
    for key in ["mcp_servers", "mcp_config_path"] {
        let (at_start, in_turn) = (start[key].take(), first[key].take());
        assert!(!at_start.is_null(), "{key}");
        assert_eq!(at_start, in_turn, "{key}");
    }
    let expected_start = json!({
        "cwd": ".",
        "cli_executable": "claude-cli",
        "enable_thinking_tail_strip": true,
        "model": "claude-opus-5-5",
        "session_id": "cs-regression",
        "system_prompt": "layer one\n\nlayer two",
        "mcp_servers": null,
        "mcp_config_path": null,
    });
    assert_eq!(start, expected_start);
    let expected_first = json!({
        "prompt": [{"type":"text","text":"[Rewind-Squash Summary]\nthe old turns\n\ngo"}, image],
        "model": "claude-opus-5-5",
        "session_id": "cs-regression",
        "system_prompt": "layer one\n\nlayer two",
        "streaming_input": true,
        "turn_id": "first",
        "poll_quota": true,
        "quota_run_id": "first",
        "effort": "high",
        "max_thinking_tokens": 8192,
        "env": {"CLAUDE_CODE_PROMPT_CACHE_TTL": "1h"},
        "context_handoff": {"at": 0.8},
        "input_boundary_endpoint": "http://127.0.0.1:1/boundary",
        "team_updates_endpoint": "http://127.0.0.1:1/team",
        "team_resume": true,
        "team_root": true,
        "mcp_servers": null,
        "mcp_config_path": null,
    });
    assert_eq!(first, expected_first);
    let transcript = resolve_claude_transcript_path("cs-regression", Path::new("."), Some(&home)).unwrap();
    let expected_second = json!({
        "prompt": "go",
        "model": "claude-opus-5-5",
        "session_id": "cs-regression",
        "system_prompt": "layer one\n\nlayer two",
        "streaming_input": true,
        "turn_id": "second",
        "poll_quota": false,
        "effort": "low",
        "max_thinking_tokens": 1024,
        "resume_session_at": "anchor-1",
        "transcript_path": transcript,
        "tail_strip_guard": {"strikes": 1, "cooldown_turns_remaining": 0},
    });
    assert_eq!(params("rewind"), expected_second);
}

#[test]
fn history_stays_the_same_after_a_soft_reject_and_a_hint() {
    let lines = vec![
        json!({"type": "system", "subtype": "init", "session_id": "claude-d4-restore-1"}).to_string(),
        json!({
            "type": "assistant",
            "uuid": "u-asst-1",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_1",
                "model": "claude-sonnet-5-5",
                "content": [
                    {"type": "thinking", "thinking": "step 1", "signature": "sig-c-1"},
                    {"type": "tool_use", "id": "tu_soft_1", "name": "mcp__harness__run_code", "input": {"code": "await h.write('x.txt','1')"}}
                ]
            }
        }).to_string(),
        json!({
            "type": "user",
            "uuid": "u-user-1",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "tu_soft_1",
                    "is_error": false,
                    "content": json!({
                        "status": "behavior_soft_reject",
                        "code": "BEHAVIOR_SOFT_REJECT",
                        "rule": "high_context_stall"
                    }).to_string()
                }]
            }
        }).to_string(),
        json!({
            "type": "assistant",
            "uuid": "u-asst-2",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_2",
                "model": "claude-sonnet-5-5",
                "content": [
                    {"type": "tool_use", "id": "tu_hint_2", "name": "mcp__harness__run_code", "input": {"code": "return await h.read('a.txt')"}}
                ]
            }
        }).to_string(),
        json!({
            "type": "user",
            "uuid": "u-user-2",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "tu_hint_2",
                    "is_error": false,
                    "content": json!({
                        "ok": true,
                        "value": {"lines": 1},
                        "_harness_hint": {"rule": "micro_hint_only", "phase": "warned"}
                    }).to_string()
                }]
            }
        }).to_string(),
        json!({
            "type": "assistant",
            "uuid": "u-asst-3",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_3",
                "model": "claude-sonnet-5-5",
                "content": [{"type": "text", "text": "done"}]
            }
        }).to_string(),
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "done"}).to_string(),
    ];

    let replay = |raw_lines: &[String]| {
        let mut parser = ClaudeStreamParser::new();
        let mut events = Vec::new();
        for line in raw_lines {
            events.extend(parser.feed_line(line).into_iter().map(|r| format!("{r:?}")));
        }
        (events, parser.safe_rewind_anchor().map(str::to_owned), parser.claude_session_id().map(str::to_owned))
    };

    let (ev1, anchor1, sid1) = replay(&lines);
    let (ev2, anchor2, sid2) = replay(&lines);
    assert_eq!(ev1, ev2, "reloaded Claude history events must be identical");
    assert_eq!(anchor1, anchor2);
    assert_eq!(sid1, sid2);
    assert_eq!(anchor1.as_deref(), Some("u-asst-3"), "closed tool_use/tool_result pairs must advance safe anchor");

    let mut p_check = ClaudeStreamParser::new();
    let tool_calls: Vec<String> = lines
        .iter()
        .flat_map(|l| p_check.feed_line(l))
        .filter_map(|ev| match ev {
            Ok(BackendEvent::Model(ModelEvent::ToolCall { call_id, .. })) => Some(call_id.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_calls, vec!["tu_soft_1".to_owned(), "tu_hint_2".to_owned()]);
}
