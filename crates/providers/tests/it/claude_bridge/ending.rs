//! How turns end: errors, time limits and cancellation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use harness_providers::claude_bridge::{
    ClaudeBridge, ClaudeBridgeConfig, ClaudeBridgeRunner, ClaudeMcpSessionEnv, ClaudeTurnOptions, SpawnedClaudeBridge,
};
use harness_types::{BackendEvent, ModelEvent, ProviderError, ThinkingLevel};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::scripted_bridge::{
    accept, answer_init, bridge_config, drain, finish_turn, next_item, options_with_tools, until, ScriptedBridge,
};

#[tokio::test]
async fn idle_without_result_is_an_explicit_error() {
    let runner = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        let id = req["id"].clone();
        match req["op"].as_str().unwrap_or("") {
            "initialize" => emit(json!({
                "type": "response", "id": id, "ok": true,
                "result": {
                    "state": "Idle", "preferred_transport": "sdk",
                    "capabilities": { "rewind_available": true, "can_tail_strip_thinking": true },
                    "selfcheck": {
                        "sdk": { "available": true, "resume_session_at_supported": true },
                        "cli": { "available": true, "version": "2.1.319", "resume_session_at_supported": true },
                        "rewind_available": true, "preferred_transport": "sdk",
                        "can_tail_strip_thinking": true, "warnings": []
                    }
                }
            })),
            "send_turn" => {
                emit(
                    json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t-x" } }),
                );
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }),
                );
                // No turn_completed/result at all: the bridge jumps straight back to Idle.
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }),
                );
            }
            "shutdown" => emit(json!({ "type": "response", "id": id, "ok": true, "result": { "state": "Closed" } })),
            _ => {}
        }
    })));
    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    let bridge = ClaudeBridge::with_runner(cfg, runner);
    let mut stream = bridge
        .run_turn(
            "sess-silent",
            "run-silent",
            "haiku",
            std::env::temp_dir().to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "hi",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .expect("turn accepted");
    let mut items = Vec::new();
    while let Some(item) = next_item(&mut stream).await {
        items.push(item);
    }
    assert!(
        items.iter().any(|i| matches!(
            i,
            Err(ProviderError::Transport { retryable: true, message })
                if message.contains("Idle without a result")
        )),
        "expected explicit idle-without-result error, got {items:?}"
    );
}

#[tokio::test]
async fn bridge_timeout_preserves_observed_usage_without_double_counting_a_result() {
    for has_result in [false, true] {
        let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| {
            if req["op"] == "initialize" {
                answer_init(req, emit);
            } else if req["op"] == "send_turn" {
                accept(req, emit);
                for (id, model, parent) in
                    [("child", "haiku", Some("tool")), ("synthetic", "<synthetic>", None), ("m1", "haiku", None)]
                {
                    emit(
                        json!({"type":"event","event":"stream_message","data":{"type":"stream_event","parent_tool_use_id":parent,"event":{"type":"message_start","message":{"id":id,"model":model,"usage":{"input_tokens":10,"cache_read_input_tokens":4000,"cache_creation_input_tokens":8000}}}}}),
                    );
                }
                for (id, input, output, parent) in [
                    ("m1", 10, 1, None),
                    ("m1", 10, 5, None),
                    ("m1", 10, 5, None),
                    ("m2", 20, 7, None),
                    ("child", 99, 99, Some("tool")),
                ] {
                    emit(
                        json!({"type":"event","event":"stream_message","data":{"type":"assistant","parent_tool_use_id":parent,"message":{"id":id,"usage":{"input_tokens":input,"output_tokens":output}}}}),
                    );
                }
                if has_result {
                    emit(
                        json!({"type":"event","event":"stream_message","data":{"type":"result","usage":{"input_tokens":40,"output_tokens":15}}}),
                    );
                }
                // No Idle: the assembled turn fails rather than silently succeeding.
            }
        })));
        let mut config = bridge_config();
        config.turn_timeout = std::time::Duration::from_millis(250);
        let bridge = ClaudeBridge::with_runner(config, runner);
        let stream = bridge
            .run_turn_with_options(
                "timeout-meter",
                "run",
                "haiku",
                ".",
                vec![],
                "go",
                ClaudeTurnOptions::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let items = drain(stream).await;
        let usage = items
            .iter()
            .filter_map(|item| match item {
                Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => {
                    Some((false, usage.input_tokens, usage.output_tokens))
                }
                Ok(BackendEvent::Model(ModelEvent::PartialUsage { usage })) => {
                    Some((true, usage.input_tokens, usage.output_tokens))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        // The duplicate and child emit no checkpoint; the same ID's changed counters replace its prior value.
        let mut expected = vec![(true, 10, 1), (true, 10, 5), (true, 30, 12)];
        if has_result {
            expected.push((false, 40, 15));
        }
        assert_eq!(usage, expected);
        let snapshots: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                Ok(BackendEvent::Model(ModelEvent::ContextSnapshot { input_tokens })) => Some(*input_tokens),
                _ => None,
            })
            .collect();
        assert_eq!(snapshots, [10, 20]);
        let cache_requests: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                Ok(BackendEvent::Model(ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens })) => {
                    Some((*cache_read_tokens, *cache_write_tokens))
                }
                _ => None,
            })
            .collect();
        assert_eq!(cache_requests, [(4000, 8000), (0, 0)]);
        assert!(
            matches!(items.last(), Some(Err(ProviderError::Transport { message, .. })) if message.contains("timed out"))
        );
    }
}

#[tokio::test]
async fn old_turn_timeout_kills_and_reaps_before_channel_handoff() {
    let killed = Arc::new(AtomicBool::new(false));
    let check_killed = killed.clone();
    let token_slot = Arc::new(Mutex::new(None::<CancellationToken>));
    let check_token = token_slot.clone();
    let mut mock = ScriptedBridge::new(Arc::new(move |req, emit| {
        match req["op"].as_str().unwrap_or("") {
            "initialize" => answer_init(req, emit),
            "send_turn" => {
                if req["params"]["prompt"] == "next" {
                    assert!(check_killed.load(Ordering::Acquire), "old process must be killed before new send_turn");
                    assert!(check_token.lock().unwrap().as_ref().unwrap().is_cancelled());
                }
                accept(req, emit);
                if req["params"]["prompt"] == "next" {
                    finish_turn(emit, "new-anchor");
                }
            }
            // No interrupt response: the old turn remains in its control RPC beyond handoff timeout.
            "interrupt" => {}
            _ => accept(req, emit),
        }
    }));
    mock.killed = killed.clone();
    let runner = Arc::new(mock);
    let mut cfg = bridge_config();
    cfg.rpc_timeout = std::time::Duration::from_secs(6);
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let old = bridge
        .run_turn_with_options(
            "handoff",
            "old",
            "haiku",
            ".",
            vec![],
            "hang",
            options_with_tools(token_slot),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let new = bridge
        .run_turn("handoff", "new", "haiku", ".", vec![], "next", None, ThinkingLevel::Low, CancellationToken::new())
        .await
        .unwrap();
    assert!(drain(old).await.iter().any(Result::is_err));
    assert!(drain(new).await.iter().any(|i| matches!(i, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert_eq!(runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").count(), 2);
    bridge.close_session("handoff");
}

#[tokio::test]
async fn every_failed_turn_exit_cancels_host_tool_token() {
    for mode in ["eof", "fault", "fault_without_error", "idle_without_result", "rpc_rejected", "timeout"] {
        let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| {
            if req["op"] == "initialize" {
                answer_init(req, emit);
                return;
            }
            if req["op"] == "send_turn" {
                if mode == "rpc_rejected" {
                    emit(
                        json!({"type":"response","id":req["id"],"ok":false,"error":{"code":"REJECTED","message":"not idle"}}),
                    );
                    return;
                }
                accept(req, emit);
                match mode {
                    "eof" => emit(Value::Null),
                    "fault" => {
                        emit(json!({"type":"event","event":"state_changed","data":{"to":"Uncertain"}}));
                        emit(
                            json!({"type":"event","event":"error","data":{"fatal":true,"code":"TOOL_STREAM_BROKEN","message":"tool in flight"}}),
                        );
                    }
                    "fault_without_error" => {
                        emit(json!({"type":"event","event":"state_changed","data":{"to":"Failed"}}))
                    }
                    "idle_without_result" => emit(json!({"type":"event","event":"state_changed","data":{"to":"Idle"}})),
                    _ => {}
                }
            }
        })));
        let mut cfg = bridge_config();
        if mode == "timeout" {
            cfg.turn_timeout = std::time::Duration::from_millis(30);
        }
        let bridge = ClaudeBridge::with_runner(cfg, runner);
        let slot = Arc::new(Mutex::new(None));
        let result = bridge
            .run_turn_with_options(
                format!("tools-{mode}"),
                "run",
                "haiku",
                ".",
                vec![],
                "go",
                options_with_tools(slot.clone()),
                CancellationToken::new(),
            )
            .await;
        match result {
            Ok(stream) => assert!(drain(stream).await.iter().any(Result::is_err), "{mode}"),
            Err(_) => assert_eq!(mode, "rpc_rejected"),
        }
        assert!(
            slot.lock().unwrap().as_ref().expect("token installed before launch").is_cancelled(),
            "{mode} left a host tool running"
        );
    }
}

#[tokio::test]
async fn terminal_fault_preserves_real_error_and_next_request_rebuilds_without_old_anchors() {
    for fault in ["Failed", "Uncertain"] {
        let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| {
            if req["op"] == "initialize" {
                answer_init(req, emit);
                return;
            }
            accept(req, emit);
            if req["op"] == "send_turn" {
                if req["params"]["prompt"] == "fault" {
                    emit(json!({"type":"event","event":"state_changed","data":{"to":fault}}));
                    // Deliberately separate writes so draining only the already queued frames cannot pass.
                    std::thread::sleep(std::time::Duration::from_millis(15));
                    emit(json!({"type":"event","event":"error","data":{
                        "fatal":true,"code":"SDK_SPECIFIC_ERROR","message":"actual SDK diagnostic"
                    }}));
                } else {
                    finish_turn(emit, req["params"]["prompt"].as_str().unwrap());
                }
            }
        })));
        let bridge = ClaudeBridge::with_runner(bridge_config(), runner.clone());
        for prompt in ["seed", "fault"] {
            let items = drain(
                bridge
                    .run_turn(
                        "fault-session",
                        prompt,
                        "haiku",
                        ".",
                        vec![],
                        prompt,
                        None,
                        ThinkingLevel::Low,
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap(),
            )
            .await;
            if prompt == "fault" {
                let errors: Vec<_> = items.iter().filter_map(|i| i.as_ref().err()).collect();
                assert_eq!(errors.len(), 1, "{items:?}");
                let error = errors[0].to_string();
                assert!(error.contains("SDK_SPECIFIC_ERROR") && error.contains("actual SDK diagnostic"), "{error}");
            }
        }
        assert!(runner.killed.load(Ordering::Acquire));
        assert!(bridge.session_observed_anchors("fault-session").is_empty());
        drain(
            bridge
                .run_turn(
                    "fault-session",
                    "new",
                    "haiku",
                    ".",
                    vec![],
                    "new-anchor",
                    None,
                    ThinkingLevel::Low,
                    CancellationToken::new(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").count(), 2);
        assert_eq!(bridge.session_observed_anchors("fault-session"), vec!["new-anchor"]);
        bridge.close_session("fault-session");
    }
}

#[tokio::test]
async fn a_panic_in_the_task_of_a_turn_costs_this_turn_but_not_the_session() {
    struct Runner {
        inner: ScriptedBridge,
        asked: AtomicUsize,
    }
    impl ClaudeBridgeRunner for Runner {
        fn supports_hot_attach(&self) -> bool {
            // The start of the first turn asks, then its task does when it strips the tail.
            assert_ne!(self.asked.fetch_add(1, Ordering::AcqRel), 1, "a bug in the turn");
            false
        }
        fn spawn(
            &self,
            node: &Path,
            script: &Path,
            cwd: &Path,
            env: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            self.inner.spawn(node, script, cwd, env)
        }
    }
    let inner = ScriptedBridge::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
        "initialize" => answer_init(req, emit),
        "send_turn" => {
            accept(req, emit);
            finish_turn(emit, "anchor");
        }
        _ => accept(req, emit),
    }));
    let runner = Arc::new(Runner { inner, asked: AtomicUsize::new(0) });
    let mut cfg = bridge_config();
    cfg.auto_strip_tail_on_idle = true;
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let turn = |run: &str| {
        let cancel = CancellationToken::new();
        bridge.run_turn("panic", run, "haiku", ".", vec![], run, None, ThinkingLevel::Low, cancel)
    };

    let events = drain(turn("first").await.unwrap()).await;
    // A stream that only ends looks like a complete answer to the runtime.
    assert!(matches!(events.last(), Some(Err(ProviderError::Transport { retryable: true, .. }))), "{events:?}");
    assert!(bridge.hot_active_turns().is_empty(), "a hot deploy would wait for this turn");

    let events = drain(turn("second").await.unwrap()).await;
    assert!(matches!(events.last(), Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. })))), "{events:?}");
    assert!(runner.inner.killed.load(Ordering::Acquire), "nobody follows the first process any more");
    let started = runner.inner.recorded_rpcs.lock().unwrap().iter().filter(|rpc| rpc["op"] == "initialize").count();
    assert_eq!(started, 2);
}

#[tokio::test]
async fn second_cancel_kills_a_bridge_that_does_not_answer_the_interrupt() {
    let interrupted = Arc::new(tokio::sync::Notify::new());
    let signal = interrupted.clone();
    let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| match req["op"].as_str() {
        Some("initialize") => answer_init(req, emit),
        Some("interrupt") => signal.notify_one(),
        _ => accept(req, emit),
    })));
    let mut cfg = bridge_config();
    cfg.rpc_timeout = std::time::Duration::from_secs(30);
    cfg.shutdown_timeout = std::time::Duration::from_secs(30);
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let (session, run, cancel) = ("deaf", "run", CancellationToken::new());
    let turn = bridge.run_turn(session, run, "haiku", ".", vec![], "wait", None, ThinkingLevel::Low, cancel);
    let stream = turn.await.unwrap();
    assert!(bridge.signal_session_cancel(session));
    interrupted.notified().await;
    assert!(bridge.signal_session_cancel(session));
    let items = tokio::time::timeout(std::time::Duration::from_secs(5), drain(stream)).await;
    let items = items.expect("the second cancel must not wait for the interrupt");
    assert!(matches!(items.last(), Some(Err(ProviderError::Cancelled))), "{items:?}");
    assert!(runner.killed.load(Ordering::Acquire));
}

#[tokio::test]
async fn the_end_of_a_run_can_be_awaited() {
    let limit = std::time::Duration::from_secs(10);
    let runner = ScriptedBridge::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
        "initialize" => answer_init(req, emit),
        "interrupt" => finish_turn(emit, "end"),
        _ => accept(req, emit),
    }));
    let config = ClaudeBridgeConfig { shutdown_timeout: limit * 3, ..bridge_config() };
    let bridge = ClaudeBridge::with_runner(config, Arc::new(runner));
    let cancel = CancellationToken::new();
    let turn = bridge.run_turn("s", "run", "haiku", ".", vec![], "go", None, ThinkingLevel::Low, cancel);
    let _events = turn.await.unwrap();
    for (session, run) in [("s", "another"), ("another", "run")] {
        tokio::time::timeout(limit, bridge.turn_settled(session, run)).await.expect("nothing to wait for");
    }
    let soon = std::time::Duration::from_millis(50);
    assert!(tokio::time::timeout(soon, bridge.turn_settled("s", "run")).await.is_err(), "it still runs");
    assert!(bridge.signal_session_cancel("s"));
    tokio::time::timeout(limit, bridge.turn_settled("s", "run")).await.expect("the run is over");
    assert!(!bridge.has_active_turn("s"));
}

#[tokio::test]
async fn a_session_that_is_closed_or_cancelled_while_its_process_starts_gets_no_turn() {
    for closed in [true, false] {
        let starting = Arc::new(tokio::sync::Notify::new());
        let signal = starting.clone();
        let (release, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(wait);
        let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| {
            assert_eq!(req["op"], "initialize", "the turn must not start");
            signal.notify_one();
            wait.lock().unwrap().recv().unwrap();
            answer_init(req, emit);
        })));
        let config = ClaudeBridgeConfig { init_timeout: std::time::Duration::from_secs(30), ..bridge_config() };
        let bridge = ClaudeBridge::with_runner(config, runner.clone());
        let cancel = CancellationToken::new();
        let turn = bridge.run_turn("s", "run", "haiku", ".", vec![], "go", None, ThinkingLevel::Low, cancel.clone());
        let turn = tokio::spawn(turn);
        starting.notified().await;
        if closed {
            bridge.close_session("s");
        } else {
            cancel.cancel();
        }
        release.send(()).unwrap();
        assert!(matches!(turn.await.unwrap(), Err(ProviderError::Cancelled)), "closed: {closed}");
        assert!(runner.killed.load(Ordering::Acquire), "closed: {closed}");
    }
}

#[tokio::test]
async fn dropped_startup_rpc_future_releases_channel_and_kills_accepted_query() {
    let accepted = Arc::new(tokio::sync::Notify::new());
    let signal = accepted.clone();
    let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| {
        if req["op"] == "initialize" {
            answer_init(req, emit);
        } else if req["op"] == "send_turn" && req["params"]["prompt"] == "lose response" {
            // Accepted query has produced output, but its RPC response never arrives.
            emit(json!({"type":"event","event":"stream_message","data":{
                "type":"assistant","uuid":"orphan","message":{"content":[{"type":"text","text":"started"}]}
            }}));
            signal.notify_one();
        } else {
            accept(req, emit);
            if req["op"] == "send_turn" {
                finish_turn(emit, "recovered");
            }
        }
    })));
    let mut cfg = bridge_config();
    cfg.rpc_timeout = std::time::Duration::from_secs(30);
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let token = Arc::new(Mutex::new(None));
    let mut start = bridge.run_turn_with_options(
        "drop-start",
        "abandoned",
        "haiku",
        ".",
        vec![],
        "lose response",
        options_with_tools(token.clone()),
        CancellationToken::new(),
    );
    tokio::select! {
        biased;
        _ = accepted.notified() => {},
        result = &mut start => panic!("must still be awaiting RPC: {}", result.is_ok()),
        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => panic!("send_turn not received"),
    }
    drop(start);
    until("drop must stop the accepted query", || runner.killed.load(Ordering::Acquire)).await;
    assert!(token.lock().unwrap().as_ref().unwrap().is_cancelled());
    assert!(!bridge.has_active_turn("drop-start"));
    let recovered = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        bridge.run_turn(
            "drop-start",
            "retry",
            "haiku",
            ".",
            vec![],
            "retry",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(drain(recovered)
        .await
        .iter()
        .any(|item| matches!(item, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert_eq!(runner.recorded_rpcs.lock().unwrap().iter().filter(|r| r["op"] == "initialize").count(), 2);
    bridge.close_session("drop-start");
}

/// The time limit of a turn is for silence: with frames coming in, a turn may take longer than turn_timeout.
#[tokio::test]
async fn claude_idle_pauses_for_silent_host_tool_and_restarts_after_it() {
    let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| match req["op"].as_str() {
        Some("initialize") => answer_init(req, emit),
        Some("send_turn") => accept(req, emit),
        _ => {}
    })));
    let idle = std::time::Duration::from_millis(250);
    let mut config = bridge_config();
    config.turn_timeout = idle;
    let bridge = ClaudeBridge::with_runner(config, runner);
    let activity = harness_providers::tool_activity::ToolActivity::default();
    let tool = activity.start();
    let mut options = ClaudeTurnOptions::default();
    options.mcp_env = Some(ClaudeMcpSessionEnv { tool_activity: activity, ..Default::default() });
    let mut stream = bridge
        .run_turn_with_options("silent-tool", "run", "haiku", ".", vec![], "go", options, CancellationToken::new())
        .await
        .unwrap();
    assert!(tokio::time::timeout(idle * 2, next_item(&mut stream)).await.is_err());
    drop(tool);
    assert!(tokio::time::timeout(idle / 2, next_item(&mut stream)).await.is_err());
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(30), next_item(&mut stream)).await.unwrap().unwrap();
    assert!(matches!(result, Err(ProviderError::Transport { message, .. }) if message.contains("timed out")));
}

/// A tool that runs on the host keeps a silent turn alive, but not one that is over anyway.
#[tokio::test]
async fn a_faulted_or_cancelled_turn_does_not_wait_for_a_running_tool() {
    let end = |faults: bool| async move {
        let runner = ScriptedBridge::new(Arc::new(move |req, emit| match req["op"].as_str().unwrap() {
            "initialize" => answer_init(req, emit),
            "interrupt" => {}
            _ => {
                accept(req, emit);
                if faults {
                    emit(json!({"type":"event","event":"state_changed","data":{"to":"Failed"}}));
                }
            }
        }));
        let bridge = ClaudeBridge::with_runner(bridge_config(), Arc::new(runner));
        let activity = harness_providers::tool_activity::ToolActivity::default();
        let _tool = activity.start();
        let mut options = ClaudeTurnOptions::default();
        options.mcp_env = Some(ClaudeMcpSessionEnv { tool_activity: activity, ..Default::default() });
        let cancel = CancellationToken::new();
        let turn = bridge.run_turn_with_options("s", "run", "haiku", ".", vec![], "go", options, cancel.clone());
        let turn = turn.await.unwrap();
        if !faults {
            cancel.cancel();
        }
        drain(turn).await.pop().unwrap().unwrap_err()
    };
    let (faulted, cancelled) = tokio::join!(end(true), end(false));
    assert!(faulted.to_string().contains("terminal fault state"), "{faulted}");
    assert!(matches!(cancelled, ProviderError::Cancelled), "{cancelled}");
}

#[tokio::test]
async fn turn_timeout_is_idle_based_while_frames_keep_arriving() {
    let runner = Arc::new(ScriptedBridge::new(Arc::new(move |req, emit| {
        if req["op"] == "initialize" {
            answer_init(req, emit);
        } else if req["op"] == "send_turn" {
            accept(req, emit);
            for i in 0..6 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                emit(
                    json!({"type":"event","event":"stream_message","data":{"type":"assistant","message":{"id":format!("m{i}"),"usage":{"input_tokens":1,"output_tokens":1}}}}),
                );
            }
            finish_turn(emit, "anchor-idle");
        }
    })));
    let mut config = bridge_config();
    config.turn_timeout = std::time::Duration::from_millis(250);
    let bridge = ClaudeBridge::with_runner(config, runner);
    let stream = bridge
        .run_turn_with_options(
            "idle-timeout",
            "run",
            "haiku",
            ".",
            vec![],
            "go",
            ClaudeTurnOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let items = drain(stream).await;
    assert!(
        !items
            .iter()
            .any(|i| matches!(i, Err(ProviderError::Transport { message, .. }) if message.contains("timed out"))),
        "{items:?}"
    );
}

#[tokio::test]
async fn a_panic_in_the_task_of_a_turn_costs_this_turn_but_not_the_session() {
    struct Runner {
        inner: ScriptedBridge,
        asked: AtomicUsize,
    }
    impl ClaudeBridgeRunner for Runner {
        fn supports_hot_attach(&self) -> bool {
            // The start of the first turn asks, then its task does when it strips the tail.
            assert_ne!(self.asked.fetch_add(1, Ordering::AcqRel), 1, "a bug in the turn");
            false
        }
        fn spawn(
            &self,
            node: &Path,
            script: &Path,
            cwd: &Path,
            env: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            self.inner.spawn(node, script, cwd, env)
        }
    }
    let inner = ScriptedBridge::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
        "initialize" => answer_init(req, emit),
        "send_turn" => {
            accept(req, emit);
            finish_turn(emit, "anchor");
        }
        _ => accept(req, emit),
    }));
    let runner = Arc::new(Runner { inner, asked: AtomicUsize::new(0) });
    let mut cfg = bridge_config();
    cfg.auto_strip_tail_on_idle = true;
    let bridge = ClaudeBridge::with_runner(cfg, runner.clone());
    let turn = |run: &str| {
        let cancel = CancellationToken::new();
        bridge.run_turn("panic", run, "haiku", ".", vec![], run, None, ThinkingLevel::Low, cancel)
    };

    let events = drain(turn("first").await.unwrap()).await;
    // A stream that only ends looks like a complete answer to the runtime.
    assert!(matches!(events.last(), Some(Err(ProviderError::Transport { retryable: true, .. }))), "{events:?}");
    assert!(bridge.hot_active_turns().is_empty(), "a hot deploy would wait for this turn");

    let events = drain(turn("second").await.unwrap()).await;
    assert!(matches!(events.last(), Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. })))), "{events:?}");
    assert!(runner.inner.killed.load(Ordering::Acquire), "nobody follows the first process any more");
    let started = runner.inner.recorded_rpcs.lock().unwrap().iter().filter(|rpc| rpc["op"] == "initialize").count();
    assert_eq!(started, 2);
}
