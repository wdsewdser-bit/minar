//! When a turn that met a rate limit is tried again.

use std::sync::Arc;
use std::time::Duration;

use harness_providers::agy_bridge::{AgyBridge, AgyBridgeConfig, AgyMcpSessionEnv};
use harness_types::{BackendEvent, ModelEvent, ProviderError};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::scripted_agy::{
    bridge_in, mcp_with_tool_tokens, next_item, read_fixture, rest, start, ScriptedAgy, ScriptedSpawn, ANSWERED,
    RATE_LIMITED, TOOL_RUNS, TOOL_WAS_RATE_LIMITED,
};
use crate::support::temp_dir::TempDir;
use crate::support::turn_events::{collect, usage};

#[tokio::test]
async fn a_429_is_tried_again_unless_the_bucket_is_empty() {
    let tmp = TempDir::new();
    let work_dir = tmp.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    // Case 1: quota still > 0 -> backoff retry succeeds
    let runner = Arc::new(ScriptedAgy::new());
    runner.usage_responses.lock().unwrap().push_back(read_fixture("usage.json"));
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"result","result":{"conversation_id":"conv-rl","status":"ERROR","error":"429 RESOURCE_EXHAUSTED: transient"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(1),
        stderr: String::new(),
    });
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-rl","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"recovered"}}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-rl","status":"SUCCESS","response":"recovered"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });

    let cfg = AgyBridgeConfig {
        agents_dir: Some(tmp.join("agents")),
        auto_register_mcp: false,
        rate_limit_max_retries: 2,
        rate_limit_initial_backoff: Duration::from_millis(20),
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg.clone(), runner.clone());
    let mut s = bridge
        .run_turn(
            "ses-rl-1",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "hi",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut got = String::new();
    while let Some(ev) = next_item(&mut s).await {
        if let Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) = ev {
            got.push_str(&text);
        }
    }
    assert_eq!(got, "recovered");

    // Case 2: bucket exhausted (remaining_fraction = 0.0) -> immediate RateLimited error with reset_time
    let exhausted_usage = serde_json::to_string(&json!({
        "command": {
            "name": "usage",
            "data": {
                "groups": [{
                    "name": "Gemini Models",
                    "buckets": [{
                        "id": "gemini-5h",
                        "name": "Five Hour Limit Remaining",
                        "window": "5h",
                        "remaining_fraction": 0.0,
                        "reset_time": "2026-11-16T05:00:00Z"
                    }]
                }]
            }
        }
    }))
    .unwrap();
    let runner2 = Arc::new(ScriptedAgy::new());
    runner2.usage_responses.lock().unwrap().push_back(exhausted_usage);
    runner2.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"result","result":{"conversation_id":"conv-rl2","status":"ERROR","error":"RESOURCE_EXHAUSTED","usage":{"input_tokens":90}}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(1),
        stderr: String::new(),
    });
    let bridge2 = AgyBridge::with_runner(cfg, runner2);
    let s2 = bridge2
        .run_turn(
            "ses-rl-2",
            "run-2",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "hi",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let events = collect(s2).await;
    let Some(Err(ProviderError::RateLimited { message, .. })) = events.last() else {
        panic!("not a rate limit: {events:?}");
    };
    assert!(message.contains("agy:gemini"), "msg={message}");
    assert!(message.contains("2026-11-16T05:00:00Z"), "msg={message}");
    // No other attempt follows, so this one counts.
    assert_eq!(usage(&events).iter().map(|usage| usage.input_tokens).collect::<Vec<_>>(), [90]);
}

#[tokio::test]
async fn rate_limit_after_tool_step_does_not_replay_the_original_task() {
    let tmp = TempDir::new();
    let work_dir = tmp.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let runner = Arc::new(ScriptedAgy::new());
    // Turn 1: the tool ran, then the next model call gets a 429.
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-side-effect"}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-side-effect","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"harness","ToolName":"bash","Arguments":{"cmd":"echo hi >> counter.txt"}}}}}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-side-effect","step_index":1,"state":"DONE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"harness","ToolName":"bash","Arguments":{"cmd":"echo hi >> counter.txt"}},"output":"hi"}}}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-side-effect","status":"ERROR","error":"429 RESOURCE_EXHAUSTED: transient"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(1),
        stderr: String::new(),
    });
    // The trap: an automatic retry would use up this script and "succeed".
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-side-effect"}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-side-effect","status":"SUCCESS","response":"REPLAYED"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    // Turn 2 continues.
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"init","conversation_id":"conv-side-effect"}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-side-effect","status":"SUCCESS","response":"continued"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });

    let cfg = AgyBridgeConfig {
        agents_dir: Some(tmp.join("agents")),
        auto_register_mcp: false,
        rate_limit_max_retries: 2,
        rate_limit_initial_backoff: Duration::from_millis(5),
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg, runner.clone());
    let mut s1 = bridge
        .run_turn(
            "ses-rl-tool",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "append a line then report",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let mut err = None;
    let mut replayed = false;
    while let Some(ev) = next_item(&mut s1).await {
        match ev {
            Err(e) => {
                err = Some(e);
                break;
            }
            Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "REPLAYED" => {
                replayed = true;
            }
            _ => {}
        }
    }
    assert!(!replayed, "original task was replayed after a side effect");
    match err.expect("rate limited error") {
        ProviderError::RateLimited { message, .. } => {
            assert!(message.contains("not sent again by itself"), "msg={message}");
            assert!(message.contains("bash"), "msg={message}");
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(runner.recorded_calls.lock().unwrap().len(), 1, "the original task must not be submitted twice");
    let (interrupted, last_tool) = bridge.session_interrupted_info("ses-rl-tool");
    assert!(interrupted, "turn with side effects must be marked interrupted");
    assert_eq!(last_tool.as_deref(), Some("bash"));

    // The next turn goes on with the prefix for interrupted turns instead of replaying the task.
    let mut s2 = bridge
        .run_turn(
            "ses-rl-tool",
            "run-2",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "continue safely",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while next_item(&mut s2).await.is_some() {}
    {
        let calls = runner.recorded_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let stdin_json: serde_json::Value = serde_json::from_str(calls[1].stdin_payload.trim()).unwrap();
        let sent = stdin_json["message"]["content"].as_str().unwrap();
        assert!(sent.starts_with("上一回合被用户中断，最后活跃工具为 bash"), "unexpected resume prefix: {sent}");
    }
}

#[tokio::test]
async fn a_stopped_turn_does_not_report_the_rate_limit_of_a_tool() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn::hangs(&[TOOL_RUNS, TOOL_WAS_RATE_LIMITED]));
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig::default());
    let cancel = CancellationToken::new();
    let mut stream = start(&bridge, &tmp, None, &cancel).await;
    while !matches!(next_item(&mut stream).await, Some(Ok(BackendEvent::Model(ModelEvent::ToolCall { .. })))) {}
    // The line that ends the tool brings no event of its own: wait until nothing runs any more.
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    let events = rest(&mut stream).await;
    assert!(
        matches!(&events[..], [Ok(BackendEvent::StateChanged { state }), Err(ProviderError::Cancelled)] if state == "interrupted"),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_rate_limited_tool_does_not_spoil_a_turn_that_ends_well() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    let script = ScriptedSpawn::exits(&[TOOL_RUNS, TOOL_WAS_RATE_LIMITED, ANSWERED], 0);
    runner.spawns.lock().unwrap().push_back(script);
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig::default());
    let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    let events = rest(&mut stream).await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert!(matches!(events.last(), Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. })))), "{events:?}");
}

/// The stream does not show every tool that ran on the host. Another try would repeat what it did.
#[tokio::test]
async fn a_tool_that_only_the_host_saw_rules_out_another_try() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    runner.spawns.lock().unwrap().extend([ScriptedSpawn::exits(&[RATE_LIMITED], 1), ScriptedSpawn::hangs(&[])]);
    let config = AgyBridgeConfig {
        rate_limit_max_retries: 2,
        rate_limit_initial_backoff: Duration::from_millis(1),
        ..Default::default()
    };
    let bridge = bridge_in(&tmp, &runner, config);
    let mcp = AgyMcpSessionEnv::default();
    let tools = mcp.tool_activity.clone();
    *runner.before_start.lock().unwrap() = Some(Box::new(move || drop(tools.start())));
    let mut stream = start(&bridge, &tmp, Some(mcp), &CancellationToken::new()).await;
    let events = rest(&mut stream).await;
    let error = events.last().unwrap().as_ref().unwrap_err();
    assert!(
        matches!(error, ProviderError::RateLimited { message, .. } if message.contains("the task is not sent again by itself")),
        "{error:?}"
    );
    assert_eq!(runner.recorded_calls.lock().unwrap().len(), 1, "no second process");
}

#[tokio::test]
async fn a_crash_after_the_model_went_on_is_not_the_rate_limit_of_a_tool() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    let goes_on = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"I try something else"}}"#;
    let crash = |lines: &[&str]| ScriptedSpawn { stderr: "panic: boom".into(), ..ScriptedSpawn::exits(lines, 2) };
    runner.spawns.lock().unwrap().push_back(crash(&[TOOL_RUNS, TOOL_WAS_RATE_LIMITED, goes_on]));
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig::default());
    let (mcp, _, turn_tools) = mcp_with_tool_tokens();
    let mut stream = start(&bridge, &tmp, Some(mcp), &CancellationToken::new()).await;
    let events = rest(&mut stream).await;
    let error = events.last().unwrap().as_ref().unwrap_err();
    assert!(matches!(error, ProviderError::Protocol { message } if message.contains("panic: boom")), "{error:?}");
    assert!(turn_tools.lock().unwrap().is_cancelled(), "a tool that still runs has nobody to answer to");

    // Without a sign of life from the model, the rate limit is the likely reason.
    runner.spawns.lock().unwrap().push_back(crash(&[TOOL_RUNS, TOOL_WAS_RATE_LIMITED]));
    let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    let events = rest(&mut stream).await;
    let error = events.last().unwrap().as_ref().unwrap_err();
    assert!(
        matches!(error, ProviderError::RateLimited { message, .. } if message.contains("(last: bash)")),
        "{error:?}"
    );
}
