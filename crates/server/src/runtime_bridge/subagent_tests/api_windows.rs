//! A child on an API model goes through several context windows: when it switches, what it keeps, and when it stops.

use super::*;

fn rollover_step(number: u64) -> Vec<ModelEvent> {
    let mut events = tool_call_events(&format!("read-{number}"), "read", json!({"path":"rollover.txt"}));
    events.insert(0, ModelEvent::ContextSnapshot { input_tokens: 2_700 });
    events.insert(
        0,
        ModelEvent::TextDelta {
            text: format!("Progress {number}. <note kind=\"progress\">LEDGER_STEP_{number}</note>"),
        },
    );
    events
}

async fn dispatch_rollover_test(
    f: &Fixture,
    provider: &RecordingSubagentProvider,
    sid: &str,
    mut args: Value,
) -> String {
    args["background"] = json!(false);
    provider.push_low(tool_call_events("delegation", "subagent", args));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent-done".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "rollover-turn",
                json!({
                    "session_id": sid, "skip_prefetch": true,
                    "content": [{"type":"text", "text":"Delegate the window test"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(sid).await["text"], "parent-done");
    let started = f.events(sid, "subagent.started");
    assert_eq!(started.len(), 1);
    started[0]["child_id"].as_str().unwrap().to_owned()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn writable_child_keeps_run_code_after_first_tool_step() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_med(tool_call_events("child-rc", "run_code", json!({"code":"console.log(1)"})));
    provider.push_med(vec![ModelEvent::TextDelta { text: "child-done".into() }]);
    let child = dispatch_rollover_test(
        &f,
        &provider,
        &sid,
        json!({"brief":"Write a file", "context":"fresh", "allow_write":true}),
    )
    .await;
    let requests = provider.take_requests();
    let names: Vec<Vec<String>> = requests
        .iter()
        .filter(|r| r.session_id.as_str() == child)
        .map(|r| {
            r.tools_schema["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .collect();
    assert!(names.len() >= 2, "{names:?}");
    for step in &names {
        assert!(step.iter().any(|n| n == "run_code"), "{names:?}");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_window_readonly_child_has_its_own_ledger() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_med(tool_call_events(
        "child-note",
        "ledger_append",
        json!({
            "task_id":"isolated", "title":"investigate", "status":"in_progress", "text":"examined", "next_step":"review"
        }),
    ));
    provider.push_med(vec![ModelEvent::TextDelta { text: "child-done".into() }]);
    let child = dispatch_rollover_test(
        &f,
        &provider,
        &sid,
        json!({"brief":"Investigate", "context":"fresh", "allow_write":false}),
    )
    .await;
    let requests = provider.take_requests();
    let request = requests.iter().find(|r| r.session_id.as_str() == child).unwrap();
    let tools = request.tools_schema["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "ledger_append"));
    assert!(!tools.iter().any(|t| t["name"] == "write" || t["name"] == "edit"));
    assert_eq!(f.events(&child, "context.bridge_ledger").len(), 1);
    assert!(f.events(&sid, "context.bridge_ledger").is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_stalled_windows_interrupt_with_remaining_tasks_first_and_resume_says_so() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    initialize_rollover_file(&f);
    // 同一条账目反复记录不算进展 / Re-recording the same note is not progress.
    for i in 1..=3 {
        let mut step = rollover_step(i);
        step[0] = ModelEvent::TextDelta { text: format!("Progress {i}. <note kind=\"progress\">SAME_NOTE</note>") };
        provider.push_med(step);
    }
    let child = dispatch_rollover_test(
        &f,
        &provider,
        &sid,
        json!({"brief":"PINNED_CHILD_TASK", "context":"fresh", "allow_write":false, "done_when":"ALL_CHECKS_GREEN"}),
    )
    .await;
    let activations = f.events(&child, "context.activated");
    assert_eq!(
        activations.iter().filter(|e| e["reason"] == "skeletal_handoff").count(),
        2,
        "activations={activations:?}; child result={:?}",
        f.events(&sid, "subagent.completed")
    );
    let states = f.events(&sid, "tool.state");
    let result = states.iter().find(|e| e["call_id"] == "delegation" && e["partial"] == true).unwrap();
    assert_eq!(result["child_id"], child);
    let text = result["output"].as_str().unwrap();
    assert!(
        text.starts_with("[被程序中断，不是做完了")
            && text.contains("连续 2 个窗口")
            && text.contains("Progress 3.")
            && text.contains("SAME_NOTE"),
        "{text}"
    );
    assert!(text.find("未结束的账本任务和下一步").unwrap() < text.find("阶段总结").unwrap(), "{text}");
    assert_eq!(f.events(&sid, "subagent.completed")[0]["status"], "paused");
    assert!(f.events(&sid, "note.recorded").is_empty());
    let stored = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT json_extract(settings_json,'$.api_child.max_rollovers') FROM session WHERE id=?1",
                [&child],
                |r| r.get::<_, u64>(0),
            )?)
        })
        .unwrap();
    assert_eq!(stored, 12);
    assert!(format!(
        "{:?}",
        provider
            .take_requests()
            .iter()
            .filter(|r| r.session_id.as_str() == child)
            .map(|r| &r.messages)
            .collect::<Vec<_>>()
    )
    .contains("ALL_CHECKS_GREEN"));

    provider.push_low(tool_call_events(
        "again",
        "subagent",
        json!({"resume":child, "brief":"CARRY_ON", "background":false}),
    ));
    provider.push_med(vec![ModelEvent::TextDelta { text: "finished".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent-done-again".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "rollover-again",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Resume it"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let requests = provider.take_requests();
    let resumed = requests.iter().find(|r| r.session_id.as_str() == child).expect("resumed child request");
    let last = format!("{:?}", resumed.messages.last().unwrap().blocks);
    assert!(
        last.contains("上次是被换窗上限中断的") && last.contains("CARRY_ON") && last.contains("ALL_CHECKS_GREEN"),
        "{last}"
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_child_interruption_is_reported_and_listed_as_paused() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    initialize_rollover_file(&f);
    provider.push_med(rollover_step(1));
    provider.push_low(tool_call_events(
        "bg",
        "subagent",
        json!({"background":true,"brief":"BG_TASK","context":"fresh","allow_write":false,"max_rollovers":0}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent-done".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "woke".into() }]);
    f.service.turn_send(&f.admin, command("bg-pause", json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Delegate in background"}]}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the interruption wakes the parent");
    let ended = f.events(&sid, "subagent.failed");
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(
        (ended[0]["status"].as_str(), ended[0]["state"].as_str()),
        (Some("paused"), Some("paused")),
        "{ended:?}"
    );
    let list = f.service.session_subagents(json!({"session_id":sid})).unwrap();
    assert_eq!(list["items"][0]["state"], "paused", "{list}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_progressing_windows_run_to_the_hard_cap() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    initialize_rollover_file(&f);
    for i in 1..=13 {
        provider.push_med(rollover_step(i));
    }
    let child = dispatch_rollover_test(
        &f,
        &provider,
        &sid,
        json!({"brief":"LONG_TASK", "context":"fresh", "allow_write":false}),
    )
    .await;
    assert_eq!(f.events(&child, "context.activated").iter().filter(|e| e["reason"] == "skeletal_handoff").count(), 12);
    let states = f.events(&sid, "tool.state");
    let text = states.iter().find(|e| e["call_id"] == "delegation" && e["partial"] == true).unwrap()["output"]
        .as_str()
        .unwrap();
    assert!(text.contains("换窗预算已用尽（12 次）") && text.contains("LEDGER_STEP_13"), "{text}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_continues_past_default_budget_with_fork_and_surviving_brief() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-low");
    initialize_rollover_file(&f);
    provider.push_low(tool_call_events("delegation", "subagent", json!({"background": false, "brief":"PINNED_CHILD_TASK","context":"fork","allow_write":false,"max_rollovers":6})));
    for i in 1..=5 {
        provider.push_low(rollover_step(i));
    }
    provider.push_low(vec![ModelEvent::TextDelta { text: "ONLY_THE_FINAL_REPORT".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent-done".into() }]);
    f.service.turn_send(&f.admin, command("rollover-fork", json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Delegate the fork window test"}]}))).await.unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "parent-done");
    let started = f.events(&sid, "subagent.started");
    let child = started[0]["child_id"].as_str().unwrap();
    let activations = f.events(child, "context.activated");
    assert_eq!(
        activations.iter().filter(|e| e["reason"] == "skeletal_handoff").count(),
        5,
        "activations={activations:?}; usage={:?}; child result={:?}",
        f.events(child, "context.usage"),
        f.events(&sid, "subagent.completed")
    );
    let completed = f.events(&sid, "subagent.completed");
    assert_eq!(completed[0]["summary"], "ONLY_THE_FINAL_REPORT");
    let requests = provider.take_requests();
    let parent = requests.iter().find(|r| r.session_id.as_str() == sid).unwrap();
    let child_requests: Vec<_> = requests.iter().filter(|r| r.session_id.as_str() == child).collect();
    assert_eq!(child_requests.len(), 6);
    assert_eq!(child_requests[0].system_layers, parent.system_layers);
    assert_eq!(child_requests[0].tools_schema, parent.tools_schema);
    let subagent_schema =
        parent.tools_schema["tools"].as_array().unwrap().iter().find(|tool| tool["name"] == "subagent").unwrap();
    assert_eq!(subagent_schema["parameters"]["properties"]["max_rollovers"]["default"], 12);
    assert!(subagent_schema["parameters"]["properties"]["done_when"].is_object());
    assert!(subagent_schema["parameters"]["properties"]["max_rollovers"].get("maximum").is_none());
    let first_new_window = child_requests[1];
    assert_ne!(first_new_window.system_layers, parent.system_layers);
    assert!(first_new_window.system_layers.iter().any(|s| s.contains("LEDGER_STEP_1")));
    assert!(first_new_window.messages.iter().any(|m| m.is_pinned
        && m.blocks.iter().any(|b| matches!(b, Block::Text { text } if text.contains("PINNED_CHILD_TASK")))));
    assert!(first_new_window
        .messages
        .iter()
        .flat_map(|m| &m.blocks)
        .any(|b| matches!(b, Block::ToolResult { content, .. } if content.contains("RECENT_TOOL_EVIDENCE"))));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_provider_failure_returns_partial_and_child_lifecycle_is_private() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    initialize_rollover_file(&f);
    provider.push_med(rollover_step(1));
    provider.push_med_error(ProviderError::Transport { message: "mock child failure".into(), retryable: false });
    let child = dispatch_rollover_test(
        &f,
        &provider,
        &sid,
        json!({"brief":"FAILURE_TASK", "context":"fresh", "allow_write":false, "max_rollovers":7}),
    )
    .await;
    let states = f.events(&sid, "tool.state");
    let partial = states.iter().find(|e| e["call_id"] == "delegation" && e["partial"] == true).unwrap();
    let text = partial["output"].as_str().unwrap();
    assert!(
        text.contains("mock child failure") && text.contains("Progress 1.") && text.contains("LEDGER_STEP_1"),
        "{text}"
    );
    assert!(f.events(&sid, "note.recorded").is_empty());
    let directory = f.service.session_list(json!({})).unwrap();
    assert!(directory["items"].as_array().unwrap().iter().any(|row| row["session_id"] == sid));
    assert!(directory["items"].as_array().unwrap().iter().all(|row| row["session_id"] != child));
    assert!(f.service.session_get(json!({"session_id":child,"include":"timeline"})).is_ok());

    // The live dispatch actor was discarded; ensure_session must rebuild from the DB.
    assert!(!f.service.sessions.lock().unwrap().contains_key(&child));
    let handle = f.service.ensure_session(&child).unwrap();
    let snapshot = handle.snapshot().await.unwrap();
    assert!(snapshot.features.enable_inline_notes && snapshot.features.enable_skeletal_handoff);
    assert!(!snapshot.features.enable_anti_slump && !snapshot.features.soft_gate && !snapshot.features.enable_browser);
    assert_eq!(snapshot.features.tool_surface_mode, harness_types::ToolSurfaceMode::ClassicTools);
    let runner = f.service.sessions.lock().unwrap()[&child].session_tool_runner.clone();
    assert_eq!(runner.readonly_tool_access, Some(true));
    for name in ["subagent", "write"] {
        let denied = runner
            .execute_in_turn(&RunId::new("test"), CallId::new(name), name.into(), json!({}), CancellationToken::new())
            .await;
        assert!(denied.is_error, "{name} must remain blocked after rebuild");
    }
    // report 不写工作区，只读子代理也可汇报 / Readonly children may report: it never writes the workspace.
    let reported = runner
        .execute_in_turn(
            &RunId::new("test"),
            CallId::new("report"),
            "report".into(),
            json!({"text":"进度"}),
            CancellationToken::new(),
        )
        .await;
    assert!(!reported.is_error, "{}", reported.output);
    f.service.session_delete(&f.admin, command("delete-parent-and-child", json!({"session_id":sid}))).await.unwrap();
    assert!(f.service.session_get(json!({"session_id":child})).is_err());
    assert!(!f.service.sessions.lock().unwrap().contains_key(&child));
    assert!(f.events(&child, "note.recorded").is_empty());
}

// The 4k override gives an effective 2250-token limit after output/rollover reserve.
const NOTE_LOW: u64 = 900;
const NOTE_HINT: u64 = 1_300;
const NOTE_URGE: u64 = 1_550;
const NOTE_FORCE: u64 = 1_800;

fn note_step(marker: &str, input_tokens: u64) -> Vec<ModelEvent> {
    vec![
        ModelEvent::ContextSnapshot { input_tokens },
        ModelEvent::TextDelta { text: format!("<note kind=\"progress\">{marker}</note>") },
    ]
}

async fn dispatch_note_test(f: &Fixture, provider: &RecordingSubagentProvider, sid: &str, limit: u64) -> String {
    dispatch_rollover_test(
        f,
        provider,
        sid,
        json!({
            "brief": "Continue until the investigation has a public answer",
            "context": "fresh", "allow_write": false, "max_rollovers": limit,
        }),
    )
    .await
}

fn note_test_rollovers(f: &Fixture, child: &str) -> usize {
    f.events(child, "context.activated").iter().filter(|e| e["reason"] == "skeletal_handoff").count()
}

fn note_test_requests(provider: &RecordingSubagentProvider, child: &str) -> Vec<PreparedRequest> {
    provider.take_requests().into_iter().filter(|r| r.session_id.as_str() == child).collect()
}

fn assert_note_followup(request: &PreparedRequest) {
    let last = request.messages.last().expect("continuation requires a user tail");
    assert_eq!(last.role, Role::User);
    assert!(last.blocks.iter().any(|block| matches!(block, Block::Text { text } if text.contains("请继续原任务"))));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_safety_block_retries_after_tool_and_finishes() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    initialize_rollover_file(&f);
    provider.push_med(tool_call_events("first", "read", json!({"path":"rollover.txt"})));
    provider.push_med(vec![
        ModelEvent::TextDelta { text: "BLOCKED_PARTIAL".into() },
        ModelEvent::Finished { finish_reason: "refusal".into(), native_finish_reason: None },
    ]);
    provider.push_med(vec![ModelEvent::TextDelta { text: "continued".into() }]);
    let child = dispatch_note_test(&f, &provider, &sid, 0).await;
    let requests = note_test_requests(&provider, &child);
    assert_eq!(requests.len(), 3);
    let mut blocks = requests[2].messages.iter().flat_map(|m| &m.blocks);
    assert!(blocks.clone().any(|b| matches!(b, Block::ToolResult { call_id, content, .. }
        if call_id.as_str() == "first" && content.contains("RECENT_TOOL_EVIDENCE"))));
    assert!(blocks.any(|b| matches!(b, Block::HarnessNote { source, .. } if source == "safety_block")));
    let reports = f.events(&sid, "subagent.completed");
    assert_eq!(reports[0]["summary"], "continued");
    assert_eq!(reports[0]["partial"], false);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_note_only_with_zero_budget_continues_at_urge_but_hands_back_at_force() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    provider.push_med(note_step("URGE_LEDGER", NOTE_URGE));
    provider.push_med(note_step("FORCE_LEDGER", NOTE_FORCE));
    let child = dispatch_note_test(&f, &provider, &sid, 0).await;
    let requests = note_test_requests(&provider, &child);
    assert_eq!(requests.len(), 2, "at zero budget Urge should continue, but Force must stop");
    assert_note_followup(&requests[1]);
    assert_eq!(note_test_rollovers(&f, &child), 0);
    let reports = f.events(&sid, "subagent.completed");
    assert_eq!(reports[0]["partial"], true);
    let summary = reports[0]["summary"].as_str().unwrap();
    assert!(
        summary.contains("换窗预算已用尽（0 次）")
            && summary.contains("URGE_LEDGER")
            && summary.contains("FORCE_LEDGER"),
        "{summary}"
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_note_only_rolls_at_urge_not_hint_and_resets_streak_in_new_window() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    provider.push_med(note_step("HINT_LEDGER", NOTE_HINT));
    provider.push_med(note_step("URGE_LEDGER", NOTE_URGE));
    provider.push_med(note_step("NEW_WINDOW_LEDGER", NOTE_LOW));
    provider.push_med(vec![ModelEvent::TextDelta { text: "FINAL_AFTER_NOTES".into() }]);
    let child = dispatch_note_test(&f, &provider, &sid, 1).await;
    let requests = note_test_requests(&provider, &child);
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].system_layers, requests[1].system_layers, "Hint must not change the epoch");
    assert_note_followup(&requests[1]);
    assert!(
        requests[2].system_layers.iter().any(|layer| layer.contains("URGE_LEDGER")),
        "Urge with budget seals the ledger into the next window"
    );
    assert_note_followup(&requests[3]);
    assert_eq!(note_test_rollovers(&f, &child), 1);
    let reports = f.events(&sid, "subagent.completed");
    assert_eq!(reports[0]["summary"], "FINAL_AFTER_NOTES");
    assert_eq!(reports[0]["partial"], false);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_two_note_only_responses_without_rollover_return_partial_ledger() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    provider.push_med(note_step("FIRST_DIFFERENT_NOTE", NOTE_LOW));
    provider.push_med(note_step("SECOND_DIFFERENT_NOTE", NOTE_HINT));
    let child = dispatch_note_test(&f, &provider, &sid, 2).await;
    let requests = note_test_requests(&provider, &child);
    assert_eq!(requests.len(), 2);
    assert_note_followup(&requests[1]);
    assert_eq!(note_test_rollovers(&f, &child), 0);
    let reports = f.events(&sid, "subagent.completed");
    assert_eq!(reports[0]["partial"], true);
    let summary = reports[0]["summary"].as_str().unwrap();
    assert!(
        summary.contains("连续两次只记录笔记")
            && summary.contains("FIRST_DIFFERENT_NOTE")
            && summary.contains("SECOND_DIFFERENT_NOTE"),
        "{summary}"
    );
    assert!(!summary.contains("换窗预算已用尽"), "{summary}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_tool_step_breaks_the_note_only_streak_without_rollover() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    initialize_rollover_file(&f);
    provider.push_med(note_step("BEFORE_TOOL", NOTE_LOW));
    let mut tool = tool_call_events("read-between-notes", "read", json!({"path":"rollover.txt"}));
    tool.insert(0, ModelEvent::ContextSnapshot { input_tokens: NOTE_LOW });
    provider.push_med(tool);
    provider.push_med(note_step("AFTER_TOOL", NOTE_LOW));
    provider.push_med(vec![ModelEvent::TextDelta { text: "FINAL_AFTER_TOOL".into() }]);
    let child = dispatch_note_test(&f, &provider, &sid, 0).await;
    let requests = note_test_requests(&provider, &child);
    assert_eq!(requests.len(), 4);
    assert_note_followup(&requests[1]);
    assert_note_followup(&requests[3]);
    assert_eq!(note_test_rollovers(&f, &child), 0);
    assert_eq!(f.events(&sid, "subagent.completed")[0]["summary"], "FINAL_AFTER_TOOL");
}

fn prose_with_note_step(prose: &str, marker: &str, input_tokens: u64) -> Vec<ModelEvent> {
    vec![
        ModelEvent::ContextSnapshot { input_tokens },
        ModelEvent::TextDelta { text: format!("{prose}\n<note kind=\"progress\">{marker}</note>") },
    ]
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_soft_watermark_is_silent_and_prose_with_note_still_rolls() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    initialize_rollover_file(&f);
    let mut read = tool_call_events("read-before-urge", "read", json!({"path":"rollover.txt"}));
    read.insert(0, ModelEvent::ContextSnapshot { input_tokens: NOTE_URGE });
    provider.push_med(read);
    provider.push_med(prose_with_note_step("已到催促线，账本已落盘，下一步由续接方继续。", "URGE_PROGRESS", NOTE_URGE));
    // Even with another rollover available, a real report at Force must end the turn.
    provider.push_med(vec![
        ModelEvent::ContextSnapshot { input_tokens: NOTE_FORCE },
        ModelEvent::TextDelta { text: "FINAL_AFTER_ROLLOVER".into() },
    ]);
    let child = dispatch_note_test(&f, &provider, &sid, 2).await;
    let requests = note_test_requests(&provider, &child);
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].system_layers, requests[1].system_layers);
    for request in &requests[..2] {
        let payload = serde_json::to_string(request).unwrap();
        assert!(!payload.contains("子任务上下文已到催促线"));
        assert!(!payload.contains("Delegation context urge"));
    }
    assert!(f.events(&child, "context.handoff_advised").is_empty());
    assert!(requests[2].system_layers.iter().any(|layer| layer.contains("URGE_PROGRESS")));
    assert_note_followup(&requests[2]);
    assert_eq!(note_test_rollovers(&f, &child), 1);
    let reports = f.events(&sid, "subagent.completed");
    assert_eq!(reports[0]["summary"], "FINAL_AFTER_ROLLOVER");
    assert_eq!(reports[0]["partial"], false);
    assert_eq!(f.events(&child, "run.finished")[0]["status"], "succeeded");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_child_prose_with_note_at_force_returns_partial_after_budget_is_used() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-med");
    initialize_rollover_file(&f);
    provider.push_med(rollover_step(1));
    provider.push_med(prose_with_note_step("只读完部分文件，下一步还有文件待查。", "FORCE_PROGRESS", NOTE_FORCE));
    let child = dispatch_note_test(&f, &provider, &sid, 1).await;
    assert_eq!(note_test_requests(&provider, &child).len(), 2);
    assert_eq!(note_test_rollovers(&f, &child), 1);
    let reports = f.events(&sid, "subagent.completed");
    assert_eq!(reports[0]["partial"], true);
    let summary = reports[0]["summary"].as_str().unwrap();
    assert!(
        summary.contains("换窗预算已用尽（1 次）")
            && summary.contains("只读完部分文件")
            && summary.contains("FORCE_PROGRESS"),
        "{summary}"
    );
    assert_eq!(f.events(&child, "run.finished")[0]["status"], "failed");
}
