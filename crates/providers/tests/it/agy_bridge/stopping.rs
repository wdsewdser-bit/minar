//! Cancellation, time limits and shutdown.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_providers::agy_bridge::{AgyBridge, AgyBridgeConfig, AgyMcpSessionEnv};
use harness_types::{BackendEvent, ModelEvent, ProviderError};
use tokio_util::sync::CancellationToken;

use super::scripted_agy::{
    bridge_in, is_tool_call, mcp_with_tool_tokens, next_item, read_fixture, rest, start, until, ScriptedAgy,
    ScriptedSpawn, RATE_LIMITED, TOOL_IS_DONE, TOOL_RUNS,
};
use crate::support::temp_dir::TempDir;

#[tokio::test]
async fn run_cancel_rejects_replaced_receiver_and_accepts_current_run() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    for _ in 0..2 {
        runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
            lines: vec![],
            delay_between_lines: Duration::ZERO,
            hold_open_after_lines: true,
            finish_tool_after: None,
            exit_code: Some(0),
            stderr: String::new(),
        });
    }
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            // Cancellation mocks must also isolate agents from the user directory.
            agents_dir: Some(tmp.join("agents")),
            auto_register_mcp: false,
            ..AgyBridgeConfig::default()
        },
        runner.clone(),
    );
    let cwd = tmp.to_string_lossy();
    let mut a = bridge
        .run_turn("s", "A", "gemini-4-hydrogen-low", cwd.as_ref(), vec![], "A", None, CancellationToken::new())
        .await
        .unwrap();
    assert!(!bridge.signal_run_cancel("other-session", "A"));
    assert!(!bridge.signal_run_cancel("s", "wrong-run"));
    assert!(bridge.signal_run_cancel("s", "A"));
    while next_item(&mut a).await.is_some() {}
    let mut b = bridge
        .run_turn("s", "B", "gemini-4-hydrogen-low", cwd.as_ref(), vec![], "B", None, CancellationToken::new())
        .await
        .unwrap();
    let kills = runner.kill_count.load(Ordering::SeqCst);
    assert!(!bridge.signal_run_cancel("s", "A"));
    assert!(!bridge.is_turn_cancelling("s"));
    assert_eq!(runner.kill_count.load(Ordering::SeqCst), kills);
    assert!(bridge.signal_run_cancel("s", "B"));
    while next_item(&mut b).await.is_some() {}
    until(|| runner.kill_count.load(Ordering::SeqCst) > kills).await;
    assert!(!bridge.signal_run_cancel("s", "B"));
}

#[tokio::test]
async fn a_stop_gives_a_running_tool_its_grace_period_and_the_next_turn_says_so() {
    let tmp = TempDir::new();
    let agents_dir = tmp.join("agents");
    let work_dir = tmp.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let runner = Arc::new(ScriptedAgy::new());
    // Turn 1: active tool step ("bash"), stays open until killed after grace period
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-steer-1","step_index":0,"state":"DONE","step_type":"user_input"}}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-steer-1","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"harness","ToolName":"bash","Arguments":{"cmd":"sleep 30"}}}}}"#.to_owned(),
        ],
        delay_between_lines: Duration::from_millis(10),
        hold_open_after_lines: true,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    // Turn 2: resumed after interruption
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-steer-1","step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"resumed ok"}}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-steer-1","step_index":2,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":10,"output_tokens":5,"thinking_tokens":2,"cache_read_tokens":5,"total_tokens":15}}}"#.to_owned(),
            r#"{"event":"result","result":{"conversation_id":"conv-steer-1","status":"SUCCESS","response":"resumed ok"}}"#.to_owned(),
        ],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });

    let cfg = AgyBridgeConfig {
        agents_dir: Some(agents_dir.clone()),
        auto_register_mcp: false,
        tool_grace_period: Duration::from_millis(180),
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg, runner.clone());

    let cancel = CancellationToken::new();
    let mut s1 = bridge
        .run_turn(
            "ses-steer",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "run command",
            None,
            cancel.clone(),
        )
        .await
        .unwrap();

    // Wait until tool call arrives
    let mut saw_tool = false;
    while let Some(ev) = next_item(&mut s1).await {
        if matches!(ev, Ok(BackendEvent::Model(ModelEvent::ToolCall { name, .. })) if name == "bash") {
            saw_tool = true;
            break;
        }
    }
    assert!(saw_tool);

    // First cancel enters tool grace period (180ms); should NOT kill immediately
    let t_cancel = Instant::now();
    cancel.cancel();
    let mut saw_interrupted = false;
    let mut saw_cancelled = false;
    while let Some(ev) = next_item(&mut s1).await {
        match ev {
            Ok(BackendEvent::StateChanged { state }) if state == "interrupted" => {
                saw_interrupted = true;
            }
            Err(ProviderError::Cancelled) => {
                saw_cancelled = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_interrupted);
    assert!(saw_cancelled);
    assert!(t_cancel.elapsed() >= Duration::from_millis(140), "grace period bypassed");
    assert_eq!(runner.kill_count.load(Ordering::SeqCst), 1);

    // Turn 2 resumes with --conversation conv-steer-1 and interrupted prefix
    let mut s2 = bridge
        .run_turn(
            "ses-steer",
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
    let mut text2 = String::new();
    while let Some(ev) = next_item(&mut s2).await {
        if let Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) = ev {
            text2.push_str(&text);
        }
    }
    assert_eq!(text2, "resumed ok");

    {
        let calls = runner.recorded_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].args.windows(2).any(|w| w == ["--conversation", "conv-steer-1"]));
        let stdin_json: serde_json::Value = serde_json::from_str(calls[1].stdin_payload.trim()).unwrap();
        let sent = stdin_json["message"]["content"].as_str().unwrap();
        assert!(
            sent.starts_with("上一回合被用户中断，最后活跃工具为 bash，不要盲目重跑非幂等命令"),
            "unexpected resume prefix: {sent}"
        );
        assert!(sent.ends_with("continue safely"));
    }
}

#[cfg(windows)]
#[tokio::test]
async fn shutdown_kills_live_child_processes() {
    use std::path::Path;

    use harness_providers::agy_bridge::{AgyCommandRunner, SpawnedAgyTurn, SystemAgyCommandRunner};

    struct LongRunningRunner;

    impl AgyCommandRunner for LongRunningRunner {
        fn version(&self, _agy_bin: &Path) -> Result<String, ProviderError> {
            Ok("1.5.9-long".to_owned())
        }
        fn usage(&self, _agy_bin: &Path) -> Result<String, ProviderError> {
            Ok(read_fixture("w14p/usage.json"))
        }
        fn mcp_add(&self, _agy_bin: &Path, _script_path: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        fn spawn_turn(
            &self,
            _agy_bin: &Path,
            _args: &[String],
            cwd: &Path,
            stdin_payload: &str,
            env_vars: &[(String, String)],
        ) -> Result<SpawnedAgyTurn, ProviderError> {
            // A real child that runs for long: the cleanup must kill it with everything below it.
            SystemAgyCommandRunner.spawn_turn(
                Path::new("ping.exe"),
                &["-n".to_owned(), "120".to_owned(), "127.0.0.1".to_owned()],
                cwd,
                stdin_payload,
                env_vars,
            )
        }
    }

    let tmp = TempDir::new();
    let work_dir = tmp.join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let cfg = AgyBridgeConfig {
        agents_dir: Some(tmp.join("agents")),
        auto_register_mcp: false,
        ..AgyBridgeConfig::default()
    };
    let bridge = AgyBridge::with_runner(cfg, Arc::new(LongRunningRunner));
    let _stream = bridge
        .run_turn(
            "ses-shutdown",
            "run-1",
            "gemini-4-hydrogen-low",
            work_dir.to_string_lossy().as_ref(),
            vec![],
            "long task",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    let pids = loop {
        let pids = bridge.live_child_pids();
        if !pids.is_empty() {
            break pids;
        }
        assert!(Instant::now() < deadline, "agy child never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(pids.iter().any(|p| harness_tools::is_process_alive(*p)));

    bridge.shutdown(Duration::from_secs(5)).await;

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if pids.iter().all(|p| !harness_tools::is_process_alive(*p)) {
            break;
        }
        assert!(Instant::now() < deadline, "child process still alive after shutdown: {pids:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(bridge.live_child_pids().is_empty());
    assert!(!bridge.has_active_turn("ses-shutdown"));
}

/// A new turn waits until the tool of the previous one had its grace period. Stop has to end that wait too.
#[tokio::test]
async fn a_turn_that_waits_for_the_previous_one_can_be_cancelled() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![r#"{"event":"step_update","step_update":{"conversation_id":"conv-wait","step_index":1,"state":"ACTIVE","step_type":"tool","tool_name":"call_mcp_tool","tool_info":{"name":"call_mcp_tool","parameters":{"ServerName":"harness","ToolName":"bash","Arguments":{"cmd":"sleep 90"}}}}}"#.to_owned()],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: true,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let config = AgyBridgeConfig {
        agents_dir: None,
        auto_register_mcp: false,
        tool_grace_period: Duration::from_secs(90),
        ..Default::default()
    };
    let bridge = AgyBridge::with_runner(config, runner);
    let workspace = tmp.to_string_lossy();
    let turn = |run, cancel| {
        bridge.run_turn("wait", run, "gemini-4-hydrogen-low", workspace.as_ref(), vec![], "hello", None, cancel)
    };
    let mut first = turn("run1", CancellationToken::new()).await.unwrap();
    while !matches!(next_item(&mut first).await.unwrap(), Ok(BackendEvent::Model(ModelEvent::ToolCall { .. }))) {}

    let stop = CancellationToken::new();
    let stop_once_it_waits = async {
        while !bridge.is_turn_cancelling("wait") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop.cancel();
    };
    let both = async { tokio::join!(turn("run2", stop.clone()), stop_once_it_waits).0 };
    let second = tokio::time::timeout(Duration::from_secs(30), both).await.expect("the wait ignored the cancellation");
    assert!(matches!(second.err(), Some(ProviderError::Cancelled)));
    assert!(bridge.has_active_turn("wait"), "the second turn waited for the first one to end");
}

#[tokio::test]
async fn silent_agy_deadline_kills_child_and_allows_next_turn() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines: vec![],
        delay_between_lines: Duration::ZERO,
        hold_open_after_lines: true,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            idle_timeout: Duration::from_millis(30),
            turn_timeout: Duration::from_secs(1),
            ..Default::default()
        },
        runner.clone(),
    );
    let (mcp, child_tools, turn_tools) = mcp_with_tool_tokens();
    let mut stream = bridge
        .run_turn(
            "deadline",
            "run1",
            "gemini-4-hydrogen-medium",
            tmp.to_string_lossy().as_ref(),
            vec![],
            "hello",
            Some(mcp),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!child_tools.is_cancelled() && !turn_tools.lock().unwrap().is_cancelled());
    let error = tokio::time::timeout(Duration::from_secs(30), std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)))
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("AGY_TIMEOUT"));
    while std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await.is_some() {}
    assert!(runner.kill_count.load(Ordering::SeqCst) > 0);
    assert!(!bridge.has_active_turn("deadline"));
    assert!(child_tools.is_cancelled() && turn_tools.lock().unwrap().is_cancelled(), "nobody waits for their answers");
}

/// Killed halfway, a tool could leave half a file behind.
#[tokio::test]
async fn a_stop_waits_for_the_running_tool_and_for_nothing_after_it() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    let tool_time = Duration::from_millis(200);
    let script = ScriptedSpawn {
        finish_tool_after: Some((tool_time, TOOL_IS_DONE.to_owned())),
        ..ScriptedSpawn::hangs(&[TOOL_RUNS])
    };
    runner.spawns.lock().unwrap().push_back(script);
    let config = AgyBridgeConfig { tool_grace_period: Duration::from_secs(600), ..Default::default() };
    let bridge = bridge_in(&tmp, &runner, config);
    let started = Instant::now();
    let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    while !is_tool_call(&next_item(&mut stream).await) {}
    assert!(bridge.signal_session_cancel("s"));
    assert!(matches!(rest(&mut stream).await.last(), Some(Err(ProviderError::Cancelled))));
    assert!(started.elapsed() >= tool_time, "the tool was still running");
}

#[tokio::test]
async fn a_second_stop_does_not_wait_for_the_running_tool() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn::hangs(&[TOOL_RUNS]));
    let config = AgyBridgeConfig { tool_grace_period: Duration::from_secs(600), ..Default::default() };
    let bridge = bridge_in(&tmp, &runner, config);
    let (mcp, _, turn_tools) = mcp_with_tool_tokens();
    let told_first = Arc::new(AtomicBool::new(false));
    let (tools, told) = (Arc::clone(&turn_tools), Arc::clone(&told_first));
    let look = move || told.store(tools.lock().unwrap().is_cancelled(), Ordering::SeqCst);
    *runner.before_kill.lock().unwrap() = Some(Box::new(look));
    let mut stream = start(&bridge, &tmp, Some(mcp), &CancellationToken::new()).await;
    while !is_tool_call(&next_item(&mut stream).await) {}
    assert!(bridge.signal_session_cancel("s"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(runner.kill_count.load(Ordering::SeqCst), 0, "after one stop the tool may finish");
    assert!(!turn_tools.lock().unwrap().is_cancelled());
    assert!(bridge.signal_session_cancel("s"));
    assert!(matches!(rest(&mut stream).await.last(), Some(Err(ProviderError::Cancelled))));
    assert!(told_first.load(Ordering::SeqCst), "the tool stops before its caller is killed, not after its end");
}

/// Until its exit the program may still write to its conversation. A subagent is closed as soon as it has answered:
/// killed at that moment, the program could leave nothing to go on with.
#[tokio::test]
async fn a_stop_after_the_answer_lets_the_program_end_by_itself() {
    const ANSWER: &str =
        r#"{"event":"result","result":{"conversation_id":"c","status":"SUCCESS","response":"All fixed."}}"#;
    let saves =
        || ScriptedSpawn { delay_between_lines: Duration::from_millis(300), ..ScriptedSpawn::exits(&[ANSWER], 0) };
    let hangs = || ScriptedSpawn::hangs(&[ANSWER]);
    let (short, long) = (Duration::from_millis(100), Duration::from_secs(600));
    for (script, grace, stops, kills) in [(saves(), long, 1, 0), (hangs(), short, 1, 1), (hangs(), long, 2, 1)] {
        let tmp = TempDir::new();
        let runner = Arc::new(ScriptedAgy::new());
        runner.spawns.lock().unwrap().push_back(script);
        let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig { tool_grace_period: grace, ..Default::default() });
        let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
        let answered = |item: &_| matches!(item, Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. }))));
        while !answered(&next_item(&mut stream).await) {}
        for _ in 0..stops {
            assert!(bridge.signal_session_cancel("s"));
        }
        assert!(rest(&mut stream).await.is_empty(), "the answer stays the last event");
        assert_eq!(runner.kill_count.load(Ordering::SeqCst), kills, "{grace:?}, {stops}");
    }
}

/// Killing a process can take long under load. The next turn does not wait for that forever.
#[tokio::test]
async fn the_late_end_of_a_turn_leaves_the_next_one_alone() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    runner.spawns.lock().unwrap().extend([ScriptedSpawn::hangs(&[]), ScriptedSpawn::hangs(&[])]);
    let (kill_now, gate) = std::sync::mpsc::channel();
    *runner.before_kill.lock().unwrap() = Some(Box::new(move || gate.recv().unwrap()));
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig { tool_grace_period: Duration::ZERO, ..Default::default() });
    let mut first = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    until(|| !bridge.live_child_pids().is_empty()).await;
    let (cwd, model) = (tmp.to_string_lossy().into_owned(), "gemini-4-hydrogen-low");
    let second = bridge.run_turn("s", "run-2", model, cwd, vec![], "go on", None, CancellationToken::new());
    let mut second = second.await.unwrap();
    kill_now.send(()).unwrap();
    assert!(matches!(rest(&mut first).await.last(), Some(Err(ProviderError::Cancelled))));
    assert!(bridge.signal_run_cancel("s", "run-2"), "the bridge still knows the second turn");
    assert!(matches!(rest(&mut second).await.last(), Some(Err(ProviderError::Cancelled))));
    assert!(!bridge.has_active_turn("s"));
}

#[tokio::test]
async fn a_stop_does_not_wait_for_the_quota() {
    for by_token in [false, true] {
        let tmp = TempDir::new();
        let runner = Arc::new(ScriptedAgy::new());
        runner.spawns.lock().unwrap().extend([ScriptedSpawn::exits(&[RATE_LIMITED], 1), ScriptedSpawn::hangs(&[])]);
        let (answer_now, gate) = std::sync::mpsc::channel::<()>();
        *runner.before_usage.lock().unwrap() = Some(Box::new(move || {
            let _ = gate.recv();
        }));
        let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig { rate_limit_max_retries: 2, ..Default::default() });
        let cancel = CancellationToken::new();
        let mut stream = start(&bridge, &tmp, None, &cancel).await;
        until(|| runner.before_usage.lock().unwrap().is_none()).await;
        if by_token {
            cancel.cancel();
        } else {
            assert!(bridge.signal_session_cancel("s"));
        }
        assert!(matches!(rest(&mut stream).await.last(), Some(Err(ProviderError::Cancelled))), "by token: {by_token}");
        assert_eq!(runner.recorded_calls.lock().unwrap().len(), 1, "no second process");
        drop(answer_now);
    }
}

#[tokio::test]
async fn a_stop_ends_the_wait_before_the_next_try() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    runner.usage_responses.lock().unwrap().push_back(read_fixture("w14p/usage.json"));
    runner.spawns.lock().unwrap().extend([ScriptedSpawn::exits(&[RATE_LIMITED], 1), ScriptedSpawn::hangs(&[])]);
    let backoff = Duration::from_secs(600);
    let config =
        AgyBridgeConfig { rate_limit_max_retries: 2, rate_limit_initial_backoff: backoff, ..Default::default() };
    let bridge = bridge_in(&tmp, &runner, config);
    let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
    // The quota is asked right before the wait.
    until(|| runner.usage_responses.lock().unwrap().is_empty()).await;
    assert!(bridge.signal_session_cancel("s"));
    assert!(matches!(rest(&mut stream).await.last(), Some(Err(ProviderError::Cancelled))));
    assert_eq!(runner.recorded_calls.lock().unwrap().len(), 1, "no second process");
}

#[tokio::test]
async fn a_stop_does_not_wait_for_a_slow_start_and_the_late_process_is_killed() {
    for by_token in [false, true] {
        let tmp = TempDir::new();
        let runner = Arc::new(ScriptedAgy::new());
        runner.spawns.lock().unwrap().push_back(ScriptedSpawn::hangs(&[]));
        let (start_now, gate) = std::sync::mpsc::channel();
        *runner.before_start.lock().unwrap() = Some(Box::new(move || gate.recv().unwrap()));
        let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig::default());
        let cancel = CancellationToken::new();
        let mut stream = start(&bridge, &tmp, None, &cancel).await;
        until(|| !runner.recorded_calls.lock().unwrap().is_empty()).await;
        if by_token {
            cancel.cancel();
        } else {
            assert!(bridge.signal_run_cancel("s", "run"));
        }
        assert!(matches!(rest(&mut stream).await[..], [Err(ProviderError::Cancelled)]), "by token: {by_token}");
        assert_eq!(runner.kill_count.load(Ordering::SeqCst), 0);
        start_now.send(()).unwrap();
        until(|| runner.kill_count.load(Ordering::SeqCst) == 1).await;
    }
}

#[tokio::test]
async fn agy_silent_host_tool_pauses_idle_but_not_cancellation() {
    for abort in [false, true] {
        let tmp = TempDir::new();
        let runner = Arc::new(ScriptedAgy::new());
        runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
            lines: vec![],
            delay_between_lines: Duration::ZERO,
            hold_open_after_lines: true,
            finish_tool_after: None,
            exit_code: Some(0),
            stderr: String::new(),
        });
        let idle = Duration::from_millis(250);
        let bridge = AgyBridge::with_runner(
            AgyBridgeConfig {
                agents_dir: None,
                auto_register_mcp: false,
                idle_timeout: idle,
                turn_timeout: Duration::from_secs(5),
                ..Default::default()
            },
            runner.clone(),
        );
        let activity = harness_providers::tool_activity::ToolActivity::default();
        let mut guard = Some(activity.start());
        let cancel = CancellationToken::new();
        let mut stream = bridge
            .run_turn(
                "silent-tool",
                "run",
                "gemini-4-hydrogen-medium",
                tmp.to_string_lossy().as_ref(),
                vec![],
                "go",
                Some(AgyMcpSessionEnv { tool_activity: activity, ..Default::default() }),
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(tokio::time::timeout(idle * 2, next_item(&mut stream)).await.is_err());
        assert_eq!(runner.kill_count.load(Ordering::SeqCst), 0);
        if abort {
            cancel.cancel();
        } else {
            drop(guard.take());
            assert!(tokio::time::timeout(idle / 2, next_item(&mut stream)).await.is_err());
        }
        let err = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(item) = next_item(&mut stream).await {
                match item {
                    Ok(BackendEvent::StateChanged { .. }) => continue,
                    Err(error) => return error,
                    other => panic!("unexpected result while waiting for termination: {other:?}"),
                }
            }
            panic!("stream closed without a terminal error");
        })
        .await
        .unwrap();
        if abort {
            assert!(matches!(err, ProviderError::Cancelled));
        } else {
            assert!(err.to_string().contains("AGY_TIMEOUT"));
        }
        assert!(runner.kill_count.load(Ordering::SeqCst) > 0);
    }
}

#[tokio::test]
async fn active_agy_turn_outlives_the_original_turn_deadline() {
    let tmp = TempDir::new();
    let runner = Arc::new(ScriptedAgy::new());
    let progress = r#"{"event":"step_update","step_update":{"conversation_id":"active","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"progress "}}"#;
    // Together the lines last longer than the deadline. A pause between two of them never does, even on a busy machine.
    let mut lines = vec![progress.to_owned(); 45];
    lines.push(
        r#"{"event":"result","result":{"conversation_id":"active","status":"SUCCESS","response":"done"}}"#.to_owned(),
    );
    runner.spawns.lock().unwrap().push_back(ScriptedSpawn {
        lines,
        delay_between_lines: Duration::from_millis(50),
        hold_open_after_lines: false,
        finish_tool_after: None,
        exit_code: Some(0),
        stderr: String::new(),
    });
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            idle_timeout: Duration::from_secs(10),
            turn_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        runner.clone(),
    );
    let mut stream = bridge
        .run_turn(
            "active-deadline",
            "run1",
            "gemini-4-hydrogen-medium",
            tmp.to_string_lossy().as_ref(),
            vec![],
            "long task",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(30), async {
        let mut finished = false;
        while let Some(item) = next_item(&mut stream).await {
            finished |= matches!(item.unwrap(), BackendEvent::Model(ModelEvent::Finished { .. }));
        }
        finished
    })
    .await
    .unwrap();
    assert!(finished);
    assert_eq!(runner.kill_count.load(Ordering::SeqCst), 0);
}
