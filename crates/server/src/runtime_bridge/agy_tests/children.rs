//! AGY as the model of a subagent.

use super::windows::NEXT_REPLY;
use super::*;
use crate::runtime_bridge::subagent::SubagentRunMeta;
use crate::runtime_bridge::test_support::{OldChild, SERVE};

async fn assert_direct_agy_subagent_usage(
    lines: Vec<String>,
    succeeds: bool,
    expected: (u64, u64, u64, u64),
    partial: bool,
    prefetch: bool,
) -> String {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    f.service.registry.set_agy_bridge(Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig {
            agy_bin: Some(f._dir.path().join("fake-agy")),
            agents_dir: None,
            brain_dir: None,
            auto_register_mcp: false,
            rate_limit_max_retries: 0,
            ..Default::default()
        },
        mock.clone(),
    )));
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    f.service.registry.set_test_availability("agy", true);
    mock.push(lines, Duration::ZERO);
    let sid = f.create();
    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        f.service.resolve_workspace_path("isolated").unwrap(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::default())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    let (result, meta) = runner
        .execute_subagent_detailed(
            CallId::new("agy-metering"),
            json!({"model":"agy/gemini-4-hydrogen-low", "context":"fresh", "allow_write":false,
               "brief":"Inspect fixture", "automatic":prefetch,
               "trigger":if prefetch { "prefetch" } else { "manual" }}),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(mock.call_count(), 1, "{}", result.output);
    let events = f.events(&sid, "subagent.completed");
    assert_eq!(events.len(), 1, "{}", result.output);
    // The words of a child that fails are its report, as on every other channel.
    assert_eq!(events[0]["partial"], !succeeds, "{}", result.output);
    assert_eq!(result.output.contains("最后文本：\nfinding finding"), !succeeds, "{}", result.output);
    let usage = meta.usage.expect("AGY subagent usage");
    assert_eq!(events[0]["usage"], json!(usage));
    assert_eq!(events[0]["usage_request_key"], meta.request_key);
    let (row, row_partial, purpose, cache_write) = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT input_uncached, output_total, cache_read, reasoning_output_subset,
                    coalesce(json_extract(native_json, '$.partial'), 0), purpose, cache_write_total
               FROM usage WHERE request_key=?1",
                [&meta.request_key],
                |r| {
                    Ok((
                        (r.get::<_, u64>(0)?, r.get::<_, u64>(1)?, r.get::<_, u64>(2)?, r.get::<_, u64>(3)?),
                        r.get::<_, bool>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<u64>>(6)?,
                    ))
                },
            )?)
        })
        .unwrap();
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.reasoning_tokens.unwrap()),
        row
    );
    assert_eq!(row, expected);
    assert_eq!(events[0]["usage_partial"], partial);
    assert_eq!(row_partial, partial);
    assert_eq!(purpose, if prefetch { "prefetch" } else { "subagent" });
    assert!(!usage.cache_write_known);
    assert_eq!(usage.cache_write_tokens, 0);
    assert_eq!(cache_write, None);
    result.output
}

/// Starts an AGY child that never answers, stops it while one of its tools is still writing, and returns the parent's result.
///
/// An automatic child has a fixed deadline; any other child is cancelled here, because its deadline does not run while a tool does.
async fn interrupted_agy_child(automatic: bool) -> ToolExecResult {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let deadline = Duration::from_secs(120);
    mock.push(vec![agy_init_line("interrupted-child")], 10 * deadline);
    let sid = f.create();
    let runner = parent_runner(&f, &sid);
    let input = json!({
        "model": "agy/gemini-4-hydrogen-low", "context": "fresh", "allow_write": !automatic, "brief": "Change the fixture",
        "automatic": automatic, "trigger": if automatic { "prefetch" } else { "manual" },
        "timeout_ms": deadline.as_millis() as u64,
    });
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let child =
        tokio::spawn(
            async move { runner.execute_subagent_detailed(CallId::new("agy-interrupted"), input, cancel).await.0 },
        );
    let child_id = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let started = f.events(&sid, "subagent.started");
            if let Some(id) = started.first().and_then(|event| event["child_id"].as_str()) {
                if mock.call_count() == 1 {
                    break id.to_owned();
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the child starts");
    let mcp = f.service.registry.bridge_mcp();
    let workspace = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(workspace.join("fixture.txt"), "wrote fixture.txt").unwrap();
    let writing = mcp.tool_activity(&child_id).start();
    if automatic {
        tokio::time::pause();
        tokio::time::advance(deadline).await;
        tokio::time::resume();
    } else {
        stop.cancel();
    }
    f.until("the child process is stopped", || mock.killed_count() != 0).await;
    let mut written = ToolExecResult::ok_readonly("wrote fixture.txt");
    written.applied_file_changes = 1;
    mcp.record_completed_for_test(&child_id, CallId::new("late-write"), "write".into(), written);
    if automatic {
        let (tools, input) = (mcp.tools_for_test(&child_id), json!({"path":"fixture.txt"}));
        tools.execute(CallId::new("late-read"), "read".into(), input, CancellationToken::new()).await;
    }
    drop(writing);
    tokio::time::timeout(Duration::from_secs(30), child).await.expect("the parent gets a result").unwrap()
}

#[harness_fixture_test::test]
async fn a_cancelled_agy_child_reports_the_files_it_changed() {
    let result = interrupted_agy_child(false).await;
    assert!(result.is_error, "{}", result.output);
    assert_eq!(result.applied_file_changes, 1, "{}", result.output);
}

#[harness_fixture_test::test]
async fn a_timed_out_agy_child_reports_a_write_that_ended_after_the_deadline() {
    let result = interrupted_agy_child(true).await;
    assert_eq!(result.applied_file_changes, 1, "{}", result.output);
    assert!(result.output.contains("wrote fixture.txt"), "{}", result.output);
}

const CHECK: &str = r#"{"name":"scan", "model":"agy/gemini-4-hydrogen-low", "context":"fresh", "task":"Check it"}"#;

/// What the model does in a turn of the CLI that never ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Begins {
    WithWords,
    /// As in the recordings of the CLI: the first reply is often only a call.
    WithACall,
}

fn push_endless_turn(mock: &AgyMock, begins: Begins) {
    let mut reply = json!({"step_type":"agent_response", "state":"DONE", "step_index":0,
        "usage":{"input_tokens":7, "output_tokens":3, "cache_read_tokens":2, "thinking_tokens":1}});
    let call = |state: &str| {
        json!({"step_type":"tool", "state":state, "step_index":1, "tool_name":"call_mcp_tool",
            "tool_info":{"name":"call_mcp_tool", "parameters":{"ServerName":"x", "ToolName":"run_code", "Arguments":{}}}})
    };
    let steps = match begins {
        Begins::WithWords => {
            reply["text_delta"] = json!("half done");
            vec![reply]
        }
        Begins::WithACall => vec![reply, call("ACTIVE"), call("DONE")],
    };
    let steps = steps.into_iter().map(|step| json!({"event":"step_update", "step_update":step}).to_string());
    mock.push([agy_init_line("noticed")].into_iter().chain(steps).collect(), Duration::from_secs(60));
}

/// The first turn of the CLI never ends. The next one answers "wrapped up".
fn push_two_turns(mock: &AgyMock, begins: Begins) {
    push_endless_turn(mock, begins);
    mock.push(vec![agy_init_line("noticed"), agy_result_line("noticed", "wrapped up")], Duration::ZERO);
}

/// Waits until the child is in its first turn. Returns its session.
async fn agy_child_begins(f: &Fixture, mock: &AgyMock, sid: &str, begins: Begins) -> String {
    let begun = || {
        let child = f.events(sid, "subagent.started").first()?["child_id"].as_str()?.to_owned();
        let begun = match begins {
            Begins::WithWords => !f.events(&child, "message.part").is_empty(),
            Begins::WithACall => mock.call_count() == 1,
        };
        begun.then_some(child)
    };
    f.until("the first turn of the child", begun).await
}

type RunningChild = (String, String, tokio::task::JoinHandle<(ToolExecResult, SubagentRunMeta)>);

/// The child "scan" in the first of the [two turns](push_two_turns), in the foreground.
async fn agy_child_in_a_turn(f: &Fixture, mock: &AgyMock) -> RunningChild {
    agy_child_with(f, mock, serde_json::from_str(CHECK).unwrap(), Begins::WithWords).await
}

async fn agy_child_with(f: &Fixture, mock: &AgyMock, input: Value, begins: Begins) -> RunningChild {
    push_two_turns(mock, begins);
    let sid = f.create();
    let runner = parent_runner(f, &sid);
    let run = tokio::spawn(async move {
        runner.execute_subagent_detailed(CallId::new("agy-noticed"), input, CancellationToken::new()).await
    });
    let child = agy_child_begins(f, mock, &sid, begins).await;
    (sid, child, run)
}

/// The CLI reads input only when a turn starts: the notice ends the turn between two tool calls and opens the next one.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_agy_child_reads_the_quota_notice_as_the_input_of_its_next_turn() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    // The account of the mock has used 10 %.
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES ('quota_automation_settings','{\"threshold_percent\":5}')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    bridge.query_usage().await.unwrap();
    let (sid, child_id, child) = agy_child_in_a_turn(&f, &mock).await;
    let tool = f.service.registry.bridge_mcp().tool_activity(&child_id).start();
    f.service.quota_tick(auth::now_ms()).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((mock.call_count(), mock.killed_count()), (1, 0), "a running tool is not cut off");
    drop(tool);
    let (result, meta) = tokio::time::timeout(Duration::from_secs(30), child).await.expect("the child ends").unwrap();
    assert!(!result.is_error && result.output.contains("wrapped up"), "{}", result.output);
    assert_eq!(mock.call_count(), 2);
    assert!(mock.last_argv().contains("--conversation noticed"), "{}", mock.last_argv());
    let prompt = mock.stdin.lock().unwrap()[1].clone();
    assert!(prompt.contains("[Harness] Quota notice: the five-hour quota is 10.0% used"), "{prompt}");
    let usage = meta.usage.expect("usage of both turns");
    assert_eq!((usage.input_tokens, usage.output_tokens, usage.cache_read_tokens), (18, 6, 2));
    for stream in [&sid, &child_id] {
        let warnings = f.events(stream, "provider.warning");
        let states: Vec<_> =
            warnings.iter().filter(|e| e["code"] == "QUOTA_CHILD_NOTICE").map(|e| e["state"].clone()).collect();
        assert_eq!(states, ["told"], "{warnings:?}");
    }
}

/// Only the session that dispatched a child writes to it, as on every other channel.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_user_can_read_an_agy_child_but_not_write_to_it() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let sid = f.create();
    mock.push(vec![agy_init_line("scan"), agy_result_line("scan", "NOTHING FOUND")], Duration::ZERO);
    let mut check: Value = serde_json::from_str(CHECK).unwrap();
    check["background"] = json!(false);
    let done = f.subagent(&sid, check).await;
    assert!(!done.is_error && done.output.contains("NOTHING FOUND"), "{}", done.output);
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();

    let shown = f.service.session_get(json!({"session_id":child, "include":"summary"})).unwrap();
    assert_eq!(shown["summary"]["session_id"], child, "{shown}");
    let turn = json!({"session_id":child, "content":[{"type":"text", "text":"hi"}]});
    let title = json!({"session_id":child, "expected_seq":f.seq(&child), "patch":{"title":"Mine"}});
    let refused = [
        f.service.turn_send(&f.admin, command("turn", turn)).await.unwrap_err(),
        f.service.session_update(&f.admin, command("title", title)).await.unwrap_err(),
        f.service.ensure_session(&child).err().expect("it has no actor of its own"),
    ];
    for error in refused {
        assert!(error.to_string().contains("PRIVATE_SUBAGENT_SESSION"), "{error}");
    }
    assert_eq!(mock.call_count(), 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_running_agy_child_is_the_input_of_its_next_turn() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let (sid, child_id, child) = agy_child_in_a_turn(&f, &mock).await;
    let message = json!({"action":"send", "names":["scan"], "task":"Look at b.rs too"});
    let sent = f.subagent(&sid, message).await;
    assert!(!sent.is_error && sent.output.contains(r#""state":"delivered""#), "{}", sent.output);
    let (result, _) = tokio::time::timeout(Duration::from_secs(60), child).await.expect("the child ends").unwrap();
    assert!(!result.is_error && result.output.contains("wrapped up"), "{}", result.output);
    let prompt = mock.stdin.lock().unwrap()[1].clone();
    assert!(prompt.contains("Look at b.rs too"), "{prompt}");
    for stream in [&sid, &child_id] {
        let shown = f.events(stream, "subagent.message");
        assert_eq!(shown.iter().map(|e| e["state"].clone()).collect::<Vec<_>>(), ["delivered"], "{shown:?}");
    }
}

/// The conversation has the task as soon as the model begins to work on it, also when it has said nothing yet.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_an_agy_child_that_only_called_tools_comes_without_its_task() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    push_endless_turn(&mock, Begins::WithACall);
    let (sid, _, child) = agy_child_with(&f, &mock, serde_json::from_str(CHECK).unwrap(), Begins::WithACall).await;
    let messages = ["Look at b.rs too", "And at c.rs"];
    let send = |message: &'static str| {
        let (f, sid) = (&f, &sid);
        async move {
            let sent = f.subagent(sid, json!({"action":"send", "names":["scan"], "task":message})).await;
            assert!(!sent.is_error && sent.output.contains(r#""state":"delivered""#), "{}", sent.output);
        }
    };
    // That a message is delivered is known at the end of the turn that it begins, so the second one ends that turn.
    tokio::join!(send(messages[0]), async {
        f.until("the turn that reads the first message", || (mock.call_count() == 2).then_some(())).await;
        send(messages[1]).await;
    });
    let (result, _) = tokio::time::timeout(Duration::from_secs(60), child).await.expect("the child ends").unwrap();
    assert!(!result.is_error && result.output.contains("wrapped up"), "{}", result.output);

    assert!(mock.last_argv().contains("--conversation noticed"), "{}", mock.last_argv());
    let prompts = mock.stdin.lock().unwrap().clone();
    let parts = |prompt: &String| ["Check it", messages[0], messages[1]].map(|part| prompt.matches(part).count());
    assert_eq!(prompts.iter().map(parts).collect::<Vec<_>>(), [[1, 0, 0], [0, 1, 0], [0, 0, 1]], "{prompts:#?}");
}

async fn child_asks(mock: &AgyMock, mode: &str) {
    child_calls(mock, "ask_parent", json!({"text":"Is a.rs or b.rs the right one?", "mode":mode})).await;
}

/// Calls a tool as the last process of the command line does.
async fn child_calls(mock: &AgyMock, tool: &str, arguments: Value) {
    let answer = child_call(mock, tool, arguments).await;
    assert_eq!(answer["ok"], true, "{answer}");
}

async fn child_call(mock: &AgyMock, tool: &str, arguments: Value) -> Value {
    let env = mock.env.lock().unwrap().last().cloned().expect("a process");
    call_tool(&env, tool, arguments).await
}

async fn child_writes_its_ledger(mock: &AgyMock) {
    let entry = json!({"task_id":"scan", "title":"Scan", "status":"in_progress", "text":"a.rs is clean",
        "next_step":"Read b.rs"});
    child_calls(mock, "ledger_append", entry).await;
}

/// The model of a child asks for a window as that of a session does. Where its budget is used up, it hears that and goes on.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_child_opens_a_new_window_inside_its_run_within_its_budget() {
    use Begins::*;
    for (budget, moves, begins) in [(1, true, WithWords), (0, false, WithWords), (0, false, WithACall)] {
        let f = Fixture::new();
        let mock = Arc::new(AgyMock::new());
        install_agy(&f.service.registry, mock.clone());
        f.service.registry.set_test_availability("agy", true);
        let mut input: Value = serde_json::from_str(CHECK).unwrap();
        input["max_rollovers"] = json!(budget);
        let (_, child_id, child) = agy_child_with(&f, &mock, input, begins).await;
        child_writes_its_ledger(&mock).await;
        child_calls(&mock, "context", json!({"action":"new"})).await;
        let (result, meta) = tokio::time::timeout(Duration::from_secs(60), child).await.expect("it ends").unwrap();
        assert!(!result.is_error && result.output.contains("wrapped up"), "{}", result.output);
        assert_eq!((mock.call_count(), mock.killed_count()), (2, 1));
        assert_eq!(!mock.last_argv().contains("--conversation noticed"), moves, "{}", mock.last_argv());
        let prompt = mock.stdin.lock().unwrap()[1].clone();
        assert_eq!((prompt.contains("Read b.rs"), prompt.contains("Check it")), (moves, moves), "{begins:?}: {prompt}");
        assert_eq!(prompt.contains("the rollover budget is used up"), !moves, "{prompt}");
        assert_eq!(f.events(&child_id, "run.started").len(), 1);
        assert_eq!(f.events(&child_id, "context.api_window").len(), usize::from(moves));
        let usage = meta.usage.expect("usage of both steps");
        assert_eq!((usage.input_tokens, usage.output_tokens, usage.cache_read_tokens), (18, 6, 2));
    }
}

/// The request for a window waits for the other calls of the reply.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_child_that_is_stopped_while_it_asks_for_a_window_opens_none() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let (sid, child_id, child) = agy_child_in_a_turn(&f, &mock).await;
    child_writes_its_ledger(&mock).await;
    let other = f.service.registry.bridge_mcp().tool_activity(&child_id).start();
    tokio::join!(child_call(&mock, "context", json!({"action":"new"})), async {
        tokio::time::sleep(NEXT_REPLY).await;
        let stop_asked =
            || f.service.registry.subagent_runs.lock().unwrap().get(&child_id)?.cancel.is_cancelled().then_some(());
        let (stopped, ()) = tokio::join!(f.subagent(&sid, json!({"action":"stop", "names":["scan"]})), async {
            f.until("the stop of the child", stop_asked).await;
            drop(other);
        });
        assert!(!stopped.is_error, "{}", stopped.output);
    });
    tokio::time::timeout(Duration::from_secs(60), child).await.expect("the child ends").unwrap();
    assert_eq!(f.events(&child_id, "run.finished")[0]["status"], "cancelled");
    assert_eq!(mock.call_count(), 1);
    assert!(f.events(&child_id, "context.api_window").is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_child_whose_conversation_is_gone_gets_its_history_and_its_ledger() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let (sid, child_id, child) = agy_child_in_a_turn(&f, &mock).await;
    child_writes_its_ledger(&mock).await;
    child_asks(&mock, "pause").await;
    tokio::time::timeout(Duration::from_secs(60), child).await.expect("the child ends").unwrap();
    bridge.close_session(&child_id);
    checkpoints::clear_backend_resume(&f.service.store, "agy", &child_id).await;

    let result = f.subagent(&sid, json!({"resume":"scan", "task":"It is b.rs", "background":false})).await;
    assert!(!result.is_error && result.output.contains("wrapped up"), "{}", result.output);
    let told = "native_agy_conversation_unavailable_reconstructed_from_history";
    assert!(result.output.contains(told), "{}", result.output);
    assert!(!mock.last_argv().contains("--conversation"), "{}", mock.last_argv());
    let prompt = mock.stdin.lock().unwrap()[1].clone();
    for part in ["Check it", "half done", "a.rs is clean", "Read b.rs", "It is b.rs"] {
        assert_eq!(prompt.matches(part).count(), 1, "{part} in {prompt}");
    }
}

/// Older versions ran an AGY child without an actor.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_child_of_an_older_version_goes_on() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let sid = f.create();
    for (n, native) in [(1, Some("old-conversation")), (2, None)] {
        let (id, model) = (format!("{sid}-subagent-old-{n}"), "gemini-4-hydrogen-low");
        let old = OldChild { provider: "agy", kind: "agy", model, brief: "OLD BRIEF", report: "OLD REPORT", native };
        old.insert(&f, &sid, &id).await;
        let conversation = native.unwrap_or("rebuilt");
        mock.push(vec![agy_init_line(conversation), agy_result_line(conversation, "NEW REPORT")], Duration::ZERO);
        let result = f.subagent(&sid, json!({"resume":id, "task":"FOLLOW UP", "background":false})).await;
        assert!(!result.is_error && result.output.contains("NEW REPORT"), "{}", result.output);
        assert_eq!(result.output.contains("reconstructed_from_history"), native.is_none(), "{}", result.output);
        let argv = mock.last_argv();
        assert_eq!(argv.contains("--conversation old-conversation"), native.is_some(), "{argv}");
        let prompt = mock.stdin.lock().unwrap().last().unwrap().clone();
        for old in ["OLD BRIEF", "OLD REPORT"] {
            assert_eq!(prompt.matches(old).count(), usize::from(native.is_none()), "{old} in {prompt}");
        }
        assert_eq!(prompt.matches("FOLLOW UP").count(), 1, "{prompt}");
        assert_eq!(f.events(&id, "run.finished").len(), 2);
        assert_eq!(load_backend_resume(&f.service.store, "agy", &id).unwrap().as_deref(), Some(conversation));
        let row = "SELECT json_extract(settings_json,'$.api_child.channel') FROM session WHERE id=?1";
        let channel = f.service.store.read_with(|c| Ok(c.query_row(row, [&id], |row| row.get::<_, String>(0))?));
        assert_eq!(channel.unwrap(), "agy_cli");
    }
}

/// The question ends the turn of the CLI, which would go on. The answer continues the same conversation.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_child_can_tell_its_parent_something_and_wait_for_an_answer() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let (sid, child_id, child) = agy_child_in_a_turn(&f, &mock).await;
    child_asks(&mock, "continue").await;
    assert_eq!(f.events(&sid, "subagent.message")[0]["direction"], "to_parent");
    assert_eq!(mock.killed_count(), 0, "it goes on");
    child_asks(&mock, "pause").await;
    let (result, _) = tokio::time::timeout(Duration::from_secs(60), child).await.expect("the child ends").unwrap();
    let question = result.output.contains("Is a.rs or b.rs the right one?");
    assert!(!result.is_error && question && result.output.contains("[subagent_question:"), "{}", result.output);
    let ended = &f.events(&child_id, "run.finished")[0];
    assert_eq!(ended["reason"], "asks_parent: Is a.rs or b.rs the right one?", "{ended}");
    assert!(f.events(&child_id, "error.recorded").is_empty(), "a question is no failure");
    let answer = json!({"resume":"scan", "task":"It is b.rs", "background":false});
    let result = f.subagent(&sid, answer).await;
    assert!(!result.is_error && result.output.contains("wrapped up"), "{}", result.output);
    assert!(mock.last_argv().contains("--conversation noticed"), "{}", mock.last_argv());
}

/// In the background the child has tools of its own, so its services wait with it.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_run_of_an_agy_child_goes_on_with_the_services_of_the_last_one() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    push_two_turns(&mock, Begins::WithWords);
    let sid = f.create();
    let runner = parent_runner(&f, &sid);
    let dispatch = |call: &str, input: Value| {
        runner.dispatch_subagent(CallId::new(call), input, CancellationToken::new(), Some(RunId::new("test-origin")))
    };
    let sent = dispatch("agy-serves", serde_json::from_str(CHECK).unwrap()).await;
    assert!(!sent.is_error, "{}", sent.output);
    let child = agy_child_begins(&f, &mock, &sid, Begins::WithWords).await;
    let serve = format!("return h.daemon_start('dev', {});", json!(SERVE));
    child_calls(&mock, "run_code", json!({"code":serve})).await;
    child_asks(&mock, "pause").await;
    let registry = &f.service.registry;
    f.until("the end of its first run", || !registry.subagent_runs.lock().unwrap().contains_key(&child)).await;
    let pid = registry.waiting_daemons()[&child].status("dev").unwrap().pid.expect("the service of the child");
    assert!(harness_tools::is_process_alive(pid));
    let sent = dispatch("agy-goes-on", json!({"resume":"scan", "task":"It is b.rs"})).await;
    assert!(!sent.is_error, "{}", sent.output);
    f.until("the end of the service with that of the second run", || !harness_tools::is_process_alive(pid)).await;
    assert!(registry.waiting_daemons().is_empty());
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_agy_child_answer_is_stored_in_order_with_few_commits() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let words: Vec<String> = (0..400).map(|n| format!("w{n} ")).collect();
    let mut lines = vec![agy_init_line("long-answer")];
    lines.extend(words.iter().map(|word| {
        json!({"event":"step_update", "step_update":{
            "step_type":"agent_response", "state":"DONE", "step_index":0, "text_delta":word
        }})
        .to_string()
    }));
    lines.push(json!({"event":"result", "result":{"status":"SUCCESS"}}).to_string());
    mock.push(lines, Duration::ZERO);
    let sid = f.create();
    let runner = parent_runner(&f, &sid);
    let before = f.service.store.write_generation();
    let input = json!({"model": "agy/gemini-4-hydrogen-low", "context": "fresh", "brief": "Write a long answer"});
    let (result, _) = runner.execute_subagent_detailed(CallId::new("agy-long"), input, CancellationToken::new()).await;
    let commits = f.service.store.write_generation() - before;
    assert!(!result.is_error, "{}", result.output);
    assert!(result.output.contains(words.concat().trim()), "{}", result.output);
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    let stored: String =
        f.events(&child, "message.part").iter().map(|part| part["text"].as_str().unwrap().to_owned()).collect();
    assert_eq!(stored, words.concat());
    assert!(commits < 100, "{commits} commits for 400 fragments");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_long_answer_keeps_both_ends_and_an_archive_handle() {
    let mut lines = agy_metering_steps();
    lines.push(
        json!({"event":"step_update", "step_update":{
            "step_type":"agent_response", "state":"DONE", "step_index":2,
            "text_delta":format!("HEAD{}TAIL", "验".repeat(9_000))
        }})
        .to_string(),
    );
    lines.push(
        json!({"event":"result", "result":{"status":"SUCCESS", "usage":{
            "input_tokens":16, "output_tokens":10, "cache_read_tokens":8, "thinking_tokens":3
        }}})
        .to_string(),
    );
    let output = assert_direct_agy_subagent_usage(lines, true, (16, 10, 8, 3), false, false).await;
    assert!(output.contains("HEAD") && output.contains("TAIL"));
    assert!(output.contains("output_truncated: true") && output.contains("h.evidence_slice"));
    assert!(output.len() < 24_000);
}

fn agy_metering_steps() -> Vec<String> {
    let mut lines = vec![agy_init_line("conv-metering")];
    for (idx, (input, output, cache_read, thinking)) in [(7, 3, 2, 1), (11, 5, 9, 4)].into_iter().enumerate() {
        lines.push(
            json!({"event":"step_update", "step_update":{
                "step_type":"agent_response", "state":"DONE", "step_index":idx, "text_delta":"finding ",
                "usage":{"input_tokens":input, "output_tokens":output,
                         "cache_read_tokens":cache_read, "thinking_tokens":thinking}
            }})
            .to_string(),
        );
    }
    lines
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_prefers_whole_terminal_summary() {
    let mut lines = agy_metering_steps();
    // Deliberately smaller in some fields: the summary must replace, not merge or take maxima.
    lines.push(
        json!({"event":"result", "result":{"status":"SUCCESS", "usage":{
            "input_tokens":16, "output_tokens":10, "cache_read_tokens":8, "thinking_tokens":3
        }}})
        .to_string(),
    );
    assert_direct_agy_subagent_usage(lines, true, (16, 10, 8, 3), false, true).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_keeps_step_subtotal_without_result() {
    assert_direct_agy_subagent_usage(agy_metering_steps(), false, (18, 8, 11, 5), true, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_keeps_step_subtotal_on_zero_error_summary() {
    let mut lines = agy_metering_steps();
    lines.push(
        json!({"event":"result", "result":{"status":"ERROR", "error":"fixture error", "usage":{
            "input_tokens":0, "output_tokens":0, "cache_read_tokens":0, "thinking_tokens":0
        }}})
        .to_string(),
    );
    assert_direct_agy_subagent_usage(lines, false, (18, 8, 11, 5), true, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_uses_nonzero_error_summary() {
    let mut lines = agy_metering_steps();
    lines.push(
        json!({"event":"result", "result":{"status":"ERROR", "error":"fixture error", "usage":{
            "input_tokens":0, "output_tokens":0, "cache_read_tokens":17, "thinking_tokens":0
        }}})
        .to_string(),
    );
    assert_direct_agy_subagent_usage(lines, false, (0, 0, 17, 0), false, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_uses_rate_limit_summary_without_retry() {
    let mut lines = agy_metering_steps();
    lines.push(
        json!({"event":"result", "result":{"status":"ERROR", "error":"RESOURCE_EXHAUSTED", "usage":{
            "input_tokens":1, "output_tokens":2, "cache_read_tokens":3, "thinking_tokens":4
        }}})
        .to_string(),
    );
    assert_direct_agy_subagent_usage(lines, false, (1, 2, 3, 4), false, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_replays_lean_fixture() {
    let fixture = include_str!("../../../../../bridge/agy/fixtures/sanitized/01-lean.jsonl");
    assert_direct_agy_subagent_usage(
        fixture.lines().map(str::to_owned).collect(),
        true,
        (415, 43, 0, 37),
        false,
        false,
    )
    .await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_replays_write_fixture() {
    let fixture = include_str!("../../../../../bridge/agy/fixtures/w14c/p2-write-default.jsonl");
    assert_direct_agy_subagent_usage(
        fixture.lines().map(str::to_owned).collect(),
        true,
        (12244, 264, 7805, 135),
        false,
        false,
    )
    .await;
}
