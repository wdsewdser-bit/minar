use super::*;

#[harness_fixture_test::test]
async fn subagent_wait_reads_mid_turn_report_without_a_second_delivery() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let finish = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        finish.clone(),
        vec![ModelEvent::TextDelta { text: "MID_TURN_CHILD_REPORT".into() }],
    ));
    provider.push_low(tool_call_events(
        "dispatch-child",
        "subagent",
        json!({"name":"review", "task":"inspect", "context":"fresh"}),
    ));
    provider.push_low(tool_call_events(
        "wait-child",
        "subagent",
        json!({"action":"wait", "names":["review"], "mode":"all"}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent received it".into() }]);
    send(&f, &sid, "wait-in-turn").await;
    // The subagent tool owns its lifecycle events; wait/list do not emit dispatch events.
    f.until("the next request to the model", || {
        (provider.requests.lock().unwrap().iter().filter(|r| r.session_id.as_str() == sid).count() == 2).then_some(())
    })
    .await;
    finish.notify_one();
    let finalized = f.finalized(&sid).await;
    assert_eq!(
        finalized["text"],
        "parent received it",
        "runs: {:?}, tools: {:?}, pending: {:?}",
        f.events(&sid, "run.finished"),
        f.events(&sid, "tool.state"),
        f.service.store.list_undelivered_job_notifications(Some(&sid))
    );
    let requests = provider.take_requests();
    assert!(requests.iter().any(|r| has_tool_result(r, "wait-child", "MID_TURN_CHILD_REPORT", false)));
    assert_eq!(requests.iter().filter(|r| r.session_id.as_str() == sid).count(), 3);
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert_eq!(f.events(&sid, "run.started").len(), 1);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn subagent_list_acknowledges_pending_reports_and_foreground_resume_replaces_old_result() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let key = format!("job_wake_paused:{sid}");
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,'true')", [key])?;
            Ok(())
        })
        .unwrap();
    let exec = |id: &str, input| {
        runner.dispatch_subagent(CallId::new(id), input, CancellationToken::new(), Some(RunId::new("test-origin")))
    };
    let pending = || f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap();
    let panel = || f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"][0].clone();
    provider.push_med(vec![ModelEvent::TextDelta { text: "OLD_REPORT".into() }]);
    let dispatched = exec("old", json!({"name":"review", "task":"review", "context":"fresh"})).await;
    assert!(!dispatched.is_error, "{}", dispatched.output);
    f.until("the state of the child in the panel", || {
        panel()["resumable"] == true && panel()["result_pending"] == true
    })
    .await;
    let old = pending()[0].id.clone();
    provider.push_med(vec![ModelEvent::TextDelta { text: "NEW_REPORT".into() }]);
    let resumed = exec("new", json!({"resume":"review", "task":"again", "background":false})).await;
    assert!(!resumed.is_error && resumed.output.contains("NEW_REPORT"), "{}", resumed.output);
    assert!(pending().is_empty());
    let notification = f.service.store.get_job_notification(&old).unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(&notification.payload).unwrap()["superseded"], true);
    let list = exec("list-new", json!({"action":"list"})).await;
    assert!(
        !list.output.contains("NEW_REPORT") && !list.output.contains("OLD_REPORT") && list.output.contains("review"),
        "{}",
        list.output
    );
    let old_wait = exec("old-wait", json!({"action":"wait","names":["review"],"timeout_ms":0})).await;
    assert_eq!(serde_json::from_str::<Value>(&old_wait.output).unwrap()["items"], json!([]));
    provider.push_med(vec![ModelEvent::TextDelta { text: "FINAL_REPORT".into() }]);
    let last = exec("last", json!({"resume":"review", "task":"final"})).await;
    assert!(!last.is_error, "{}", last.output);
    f.until("the state of the child in the panel", || {
        panel()["resumable"] == true && panel()["result_pending"] == true
    })
    .await;
    let list = exec("list-final", json!({"action":"list"})).await;
    assert!(list.output.contains("FINAL_REPORT"), "{}", list.output);
    assert!(pending().is_empty());
    assert_eq!(panel()["result_pending"], false);
    f.shutdown().await;
}

/// A report that was read is confirmed in the store, whose only writer may be busy. With a single async worker nothing
/// else would move if that worker waited for the commit.
#[harness_fixture_test::test(flavor = "current_thread")]
async fn reading_a_child_report_leaves_the_worker_free_during_a_slow_commit() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let paused = format!("job_wake_paused:{sid}");
    f.service.store.write_with(move |tx, _| harness_store::meta::set_raw(tx, &paused, "true")).unwrap();
    let exec = |id: &str, input| {
        runner.dispatch_subagent(CallId::new(id), input, CancellationToken::new(), Some(RunId::new("test-origin")))
    };
    provider.push_med(vec![ModelEvent::TextDelta { text: "CHILD_REPORT".into() }]);
    let dispatched = exec("child", json!({"name":"review", "task":"review", "context":"fresh"})).await;
    assert!(!dispatched.is_error, "{}", dispatched.output);
    f.until("the state of the child in the panel", || {
        let child = f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"][0].clone();
        (child["resumable"] == true && child["result_pending"] == true).then_some(())
    })
    .await;

    let writer = permissions::tests::hold_writer(&f.service.store);
    let (free, freed) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let _ = freed.recv_timeout(Duration::from_secs(3));
        drop(writer);
    });
    let list = exec("list", json!({"action":"list"}));
    tokio::pin!(list);
    tokio::select! {
        biased;
        _ = &mut list => panic!("the worker waited for the commit"),
        _ = tokio::time::sleep(Duration::from_millis(150)) => {}
    }
    free.send(()).unwrap();
    let list = list.await;
    assert!(list.output.contains("CHILD_REPORT"), "{}", list.output);
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn subagent_tool_rejects_empty_task_and_lists_named_children_in_all_states() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let runner = f.service.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    let exec = |call, input| runner.execute(CallId::new(call), "subagent".into(), input, CancellationToken::new());
    for input in [
        json!({}),
        json!({"task":"", "brief":"do not use the alias here"}),
        json!({"task":" \t\n\u{3000}"}),
        json!({"brief":"   ", "background":false}),
    ] {
        let result = exec("empty-task", input).await;
        assert!(result.is_error, "{}", result.output);
        assert!(result.output.contains("'task'") && result.output.contains("non-empty"), "{}", result.output);
    }
    let empty = exec("empty-list", json!({"action":"list"})).await;
    assert!(!empty.is_error);
    assert_eq!(serde_json::from_str::<Value>(&empty.output).unwrap(), json!({"items":[]}));
    assert!(f.events(&sid, "subagent.started").is_empty());
    assert!(provider.take_requests().is_empty());

    let finish_success = Arc::new(tokio::sync::Notify::new());
    provider
        .med_scripts
        .lock()
        .unwrap()
        .push_back(ScriptAction::Wait(finish_success.clone(), vec![ModelEvent::TextDelta { text: "验".repeat(220) }]));
    provider
        .high_scripts
        .lock()
        .unwrap()
        .push_back(ScriptAction::Hang { cancelled: Arc::new(AtomicBool::new(false)), started: None });
    let task = "fx.js. Do not include the second sentence";
    // Exercise the actual background tool admission path with a real parent run.
    provider.push_low(tool_call_events("named-first", "subagent", json!({"task":task, "context":"fresh"})));
    provider.push_low(tool_call_events(
        "named-second",
        "subagent",
        json!({"task":task, "tier":"high", "context":"fresh"}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent continued".into() }]);
    send(&f, &sid, "named-dispatch").await;
    assert_eq!(f.finalized(&sid).await["text"], "parent continued");
    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 2);
    let first = started[0]["child_id"].as_str().unwrap();
    let second = started[1]["child_id"].as_str().unwrap();
    let requests = provider.take_requests();
    for (call, name, child) in [("named-first", "fx-js", first), ("named-second", "fx-js-2", second)] {
        let identity = json!({"name":name,"child_id":child,"task_summary":"fx.js."});
        assert!(
            requests.iter().any(|r| has_tool_result(r, call, &identity.to_string(), false)),
            "missing admission: {identity}"
        );
    }
    let timeout = exec("wait-running", json!({"action":"wait", "mode":"any", "timeout_ms":100})).await;
    let timeout: Value = serde_json::from_str(&timeout.output).unwrap();
    assert_eq!(timeout["timed_out"], true);
    assert_eq!(timeout["items"].as_array().unwrap().len(), 2);
    let list = exec("list-running", json!({"action":"list"})).await;
    let list: Value = serde_json::from_str(&list.output).unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
    assert!(list["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| item["status"] == "running" && item["resumable"] == false));

    provider.push_low(vec![ModelEvent::TextDelta { text: "received success".into() }]);
    finish_success.notify_one();
    let success = f.until("the notice about the child: succeeded", || notice(&f, &sid, "succeeded")).await;
    assert_eq!(success["notification"]["summary"], format!("子代理 fx-js（fx.js.）成功：{}", "验".repeat(200)));
    provider.push_low(vec![ModelEvent::TextDelta { text: "received stop".into() }]);
    assert_eq!(
        f.service.session_stop_subagent(json!({"session_id":sid,"subagent_id":second})).unwrap()["status"],
        "requested"
    );
    let interruption = f.until("the notice about the child: interrupted", || notice(&f, &sid, "interrupted")).await;
    assert_eq!(interruption["notification"]["child_id"], second);
    assert!(interruption["notification"]["summary"]
        .as_str()
        .unwrap()
        .starts_with("子代理 fx-js-2（fx.js.）已中断：被中断："));

    let mut long_task = "查".repeat(45);
    long_task.push_str("。这一句不需要显示");
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Error(ProviderError::Transport {
        message: "mid-stream network fixture failure".into(),
        retryable: false,
    }));
    provider.push_low(tool_call_events(
        "named-fail",
        "subagent",
        json!({"name":"fleet-js", "task":long_task, "context":"fresh"}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent waiting for notice".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "received failure".into() }]);
    // Let the previous wake turn settle before submitting a real user turn.
    f.runs_finish(&sid, 3).await;
    send(&f, &sid, "named-fail-turn").await;
    let failed = f.until("the notice about the child: failed", || notice(&f, &sid, "failed")).await;
    let failed = &failed["notification"];
    assert_eq!(failed["task_summary"], "查".repeat(40));
    let prefix = format!("子代理 fleet-js（{}）失败：传输错误：", "查".repeat(40));
    assert!(failed["summary"].as_str().unwrap().starts_with(&prefix), "{failed}");
    assert!(failed["error"].as_str().unwrap().contains("mid-stream network fixture failure"), "{failed}");

    f.until("the delivery of all notices", || {
        f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty()
    })
    .await;
    let via_script = runner
        .execute(
            CallId::new("wait-script"),
            "run_code".into(),
            json!({"code":"return await h.subagent_wait({names:['fx-js'], mode:'all', timeout_ms:100});"}),
            CancellationToken::new(),
        )
        .await;
    assert!(
        !via_script.is_error && !via_script.output.contains(&"验".repeat(220)) && via_script.output.contains("items"),
        "{}",
        via_script.output
    );
    let list = exec("list-terminal", json!({"action":"list"})).await;
    let list: Value = serde_json::from_str(&list.output).unwrap();
    let children = list["items"].as_array().unwrap();
    assert_eq!(children.len(), 3);
    for (name, id, status) in [
        ("fx-js", first, "succeeded"),
        ("fx-js-2", second, "interrupted"),
        ("fleet-js", failed["child_id"].as_str().unwrap(), "failed"),
    ] {
        let item = children.iter().find(|item| item["name"] == name).unwrap();
        assert_eq!(item["child_id"], id);
        assert!(item.get("report").is_none(), "{item}");
        assert_eq!(item["status"], status, "{item}");
        assert_eq!(item["resumable"], true, "{item}");
        assert!(item["last_activity_at_ms"].as_i64().unwrap() > 0);
        assert_eq!(item["failure_reason"].is_null(), status == "succeeded", "{item}");
    }
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn upstream_safeguard_notice_keeps_model_tag_and_original_excerpt_without_retry() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let original = format!("safeguards flagged / Details: [reasoning_extraction] {}", "原".repeat(160));
    provider.push_med_error(ProviderError::Protocol { message: original.clone() });
    provider.push_low(tool_call_events(
        "safeguard-child",
        "subagent",
        json!({
            "name":"check-js", "task":"Review parser tests", "context":"fresh"
        }),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent continues".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent sees error".into() }]);
    send(&f, &sid, "safeguard-parent").await;
    let failed = f.until("the notice about the child: failed", || notice(&f, &sid, "failed")).await;
    let failed = &failed["notification"];
    let terminal = f.events(&sid, "subagent.failed").pop().unwrap();
    let provider_error = terminal["error"].as_str().unwrap();
    assert!(provider_error.contains(&original), "{terminal}");
    let expected_excerpt: String = provider_error.chars().take(160).collect();
    assert_eq!(failed["summary"], format!("子代理 check-js（Review parser tests）失败：上游安全过滤误报（模型 model-med 拦截，细节标签 reasoning_extraction，与任务内容不一定相关）：{expected_excerpt}"));
    let requests = provider.take_requests();
    let child_requests: Vec<_> =
        requests.iter().filter(|r| r.session_id.as_str() == failed["child_id"].as_str().unwrap()).collect();
    assert_eq!(child_requests.len(), 1, "an upstream filter must not retry or switch models");
    assert_eq!(child_requests[0].model_id, "model-med");
    f.shutdown().await;
}

#[test]
fn subagent_failure_details_recognize_upstream_markers_and_other_categories() {
    use super::super::subagent_background::failure_reason;
    for (raw, label) in [
        (
            "reasoning_extraction",
            "上游安全过滤误报（模型 Sonnet 拦截，细节标签 reasoning_extraction，与任务内容不一定相关）",
        ),
        ("AUP rejection", "上游安全过滤误报（模型 Sonnet 拦截，细节标签 AUP，与任务内容不一定相关）"),
        ("safeguards flagged", "上游安全过滤误报（模型 Sonnet 拦截，细节标签 未提供，与任务内容不一定相关）"),
        ("auth required", "被拒"),
        ("deadline exceeded", "超时"),
        ("protocol error", "模型报错"),
        ("cancelled", "被中断"),
        ("transport error", "传输错误"),
        ("transport error: connection refused", "传输错误"),
        ("request refused", "被拒"),
    ] {
        assert_eq!(failure_reason(raw, Some("Sonnet"), false, false), format!("{label}：{raw}"));
    }
}

async fn send(f: &Fixture, sid: &str, id: &str) {
    f.service
        .turn_send(
            &f.admin,
            command(
                id,
                json!({
                    "session_id": sid, "skip_prefetch": true,
                    "content": [{"type":"text", "text":"Work independently"}]
                }),
            ),
        )
        .await
        .unwrap();
}

fn has_tool_result(request: &PreparedRequest, id: &str, expected: &str, is_error: bool) -> bool {
    request.messages.iter().flat_map(|m| &m.blocks).any(|block| {
        matches!(block, Block::ToolResult { call_id, content, is_error: error, .. }
            if call_id.as_str() == id && content.contains(expected) && *error == is_error)
    })
}

/// The card that brings the parent a child's result. Results that are ready together share one card: it is
/// narrowed to the matching one.
fn notice(f: &Fixture, parent: &str, status: &str) -> Option<Value> {
    f.events(parent, "input.enqueued").into_iter().find_map(|mut card| {
        let jobs = card["notification"]["jobs"].as_array().cloned().unwrap_or_default();
        if let Some(job) = jobs.into_iter().find(|job| job["status"] == status) {
            card["notification"] = job;
        }
        (card["notification"]["status"] == status).then_some(card)
    })
}

/// Start the fence while the children still wait at their gates, then let them run into it.
async fn parked_manifest(old: &Arc<RuntimeService>, deploy: u64, gates: &[Arc<tokio::sync::Notify>]) -> Vec<u8> {
    let fence = {
        let old = old.clone();
        tokio::spawn(async move { old.hot_fence_manifest(deploy, &crate::HotWriteGate::default()).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    gates.iter().for_each(|gate| gate.notify_one());
    tokio::time::timeout(Duration::from_secs(30), fence).await.unwrap().unwrap().unwrap()
}

/// The next brain on the same store, before it binds a manifest.
fn next_brain(old: &RuntimeService) -> Arc<RuntimeService> {
    // The old process would be gone by now. Here it still shuts down, and must not wait 30 s for these children.
    old.registry.subagent_runs.lock().unwrap().values().for_each(|run| run.done.cancel());
    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(old.registry.get_provider("tiered").unwrap());
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let bindings = old.default_bindings.lock().unwrap().clone();
    Arc::new(RuntimeService::assemble_pre_resume(old.store.clone(), dispatcher, registry, bindings))
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_parks_background_api_subagent_and_notifies_parent_once_on_new_version() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let old = f.service.clone();
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let release = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        release.clone(),
        tool_call_events(
            "child-read",
            "read",
            json!({"path":"missing.txt", "rationale":"inspect a file before the hot switch"}),
        ),
    ));
    provider
        .med_scripts
        .lock()
        .unwrap()
        .push_back(ScriptAction::Events(vec![ModelEvent::TextDelta { text: "CHILD_DONE_ON_NEW".into() }]));
    provider.push_low(tool_call_events("bg-hot", "subagent", json!({"brief":"scan", "context":"fresh"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent idle".into() }]);
    send(&f, &sid, "hot-bg-parent").await;
    f.finalized(&sid).await;
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    let child_requests = || provider.requests.lock().unwrap().iter().filter(|r| r.session_id.as_str() == child).count();
    f.until("the next request to the model", || child_requests() == 1).await;
    let manifest = parked_manifest(&old, 61, &[release]).await;
    let packed: Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!(packed["native_turns"][0]["child"]["child_id"], child.as_str());
    assert_eq!(child_requests(), 1, "the next step must wait for the new version");
    assert!(notice(&f, &sid, "succeeded").is_none());
    old.hot_commit_detach(61, &manifest).await.unwrap();
    let new = next_brain(&old);
    new.hot_bind_manifest(&manifest).await.unwrap();
    new.hot_attach_after_go(&manifest).await.unwrap();
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_SAW_CHILD".into() }]);
    new.hot_resume_native(61, None, Some("[部署 61] 已切换到 next。")).await.unwrap();
    let done = f.until("the notice about the child: succeeded", || notice(&f, &sid, "succeeded")).await;
    assert!(done["notification"]["output"].as_str().unwrap().contains("CHILD_DONE_ON_NEW"));
    f.runs_finish(&sid, 2).await;
    assert_eq!(child_requests(), 2);
    assert_eq!(
        f.events(&sid, "input.enqueued").iter().filter(|e| e["notification"]["status"] == "succeeded").count(),
        1
    );
    assert_eq!(f.events(&sid, "subagent.completed").iter().filter(|e| e["child_id"] == child.as_str()).count(), 1);
    assert!(new.registry.subagent_runs.lock().unwrap().is_empty());
    assert!(new.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    new.shutdown().await;
}

/// A child that stops between the fence and the commit refuses the switch. Nothing may have
/// changed by then: the other parked child still finishes on the old version and reports back.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_refused_at_commit_keeps_the_other_subagent_on_the_old_version() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let old = f.service.clone();
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let gates = [Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new())];
    for gate in &gates {
        provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(
            gate.clone(),
            tool_call_events(
                "child-read",
                "read",
                json!({"path":"missing.txt", "rationale":"inspect a file before the hot switch"}),
            ),
        ));
    }
    provider
        .med_scripts
        .lock()
        .unwrap()
        .push_back(ScriptAction::Events(vec![ModelEvent::TextDelta { text: "KEPT_DONE_ON_OLD".into() }]));
    provider.push_low(tool_call_events("bg-kept", "subagent", json!({"brief":"scan", "context":"fresh"})));
    provider.push_low(tool_call_events("bg-stopped", "subagent", json!({"brief":"scan", "context":"fresh"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent idle".into() }]);
    send(&f, &sid, "hot-refused-parent").await;
    f.finalized(&sid).await;
    let started = f.events(&sid, "subagent.started");
    let [kept, stopped] = [0, 1].map(|i| started[i]["child_id"].as_str().unwrap().to_owned());
    let child_requests = || provider.requests.lock().unwrap().iter().filter(|r| r.session_id.as_str() != sid).count();
    f.until("the next request to the model", || child_requests() == 2).await;
    let manifest = parked_manifest(&old, 62, &gates).await;
    let mut packed: Value = serde_json::from_slice(&manifest).unwrap();
    // The stopped child comes last, so an early change to the other one would show.
    packed["native_turns"].as_array_mut().unwrap().sort_by_key(|turn| turn["child"]["child_id"] == stopped.as_str());
    assert_eq!(packed["native_turns"][0]["child"]["child_id"], kept.as_str());
    old.registry.subagent_runs.lock().unwrap()[&stopped].cancel.cancel();
    let refused = old.hot_commit_detach(62, &serde_json::to_vec(&packed).unwrap()).await;
    assert!(refused.is_err(), "a stopped child cannot be handed over");
    for _ in 0..2 {
        provider.push_low(vec![ModelEvent::TextDelta { text: "parent read the notice".into() }]);
    }
    old.hot_abort(62, None, "[部署 62] 未切换").await.unwrap();
    // Both children end at about the same time. Then one message tells the parent about both.
    f.until("the input of the parent", || {
        f.events(&sid, "input.enqueued").into_iter().find(|e| e.to_string().contains("KEPT_DONE_ON_OLD"))
    })
    .await;
    let done = f.events(&sid, "subagent.completed");
    assert_eq!(done.iter().map(|e| e["child_id"].as_str().unwrap()).collect::<Vec<_>>(), [kept.as_str()]);
    f.shutdown().await;
}

/// The switch goes on without a child whose session refuses its run, and its parent hears about it once.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_reports_a_subagent_that_the_new_version_cannot_adopt() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let old = f.service.clone();
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let gate = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        gate.clone(),
        tool_call_events(
            "child-read",
            "read",
            json!({"path":"missing.txt", "rationale":"inspect a file before the hot switch"}),
        ),
    ));
    provider.push_low(tool_call_events("bg-refused", "subagent", json!({"brief":"scan", "context":"fresh"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent idle".into() }]);
    send(&f, &sid, "hot-refused-child").await;
    f.finalized(&sid).await;
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    f.until("the next request to the model", || {
        provider.requests.lock().unwrap().iter().any(|r| r.session_id.as_str() == child)
    })
    .await;
    let manifest = parked_manifest(&old, 63, &[gate]).await;
    old.hot_commit_detach(63, &manifest).await.unwrap();
    let new = next_brain(&old);
    new.hot_bind_manifest(&manifest).await.unwrap();
    let (_, session, _) = new.hot_sessions().into_iter().find(|(id, ..)| *id == child).unwrap();
    session.shutdown().await.unwrap();

    new.hot_attach_after_go(&manifest).await.unwrap();

    provider.push_low(vec![ModelEvent::TextDelta { text: "parent read the notice".into() }]);
    // The child may have been cleaned up by now. As long as it is listed, the error names it.
    if let Err(error) = new.hot_resume_native(63, None, Some("[部署 63] 已切换到 next。")).await {
        assert!(error.contains(&child), "the broken session is named: {error}");
    }
    let ended = f.until("the notice about the child: failed", || notice(&f, &sid, "failed")).await;
    assert_eq!(ended["notification"]["child_id"], child.as_str());
    f.runs_finish(&sid, 2).await;
    let notices =
        f.events(&sid, "input.enqueued").into_iter().filter(|e| e["notification"]["child_id"] == child.as_str());
    assert_eq!(notices.count(), 1);
    assert_eq!(f.events(&child, "run.finished").len(), 1);
    assert!(new.registry.subagent_runs.lock().unwrap().is_empty());
    new.shutdown().await;
}

/// The notice waits behind the running step and then joins the next request as a message of its own.
#[harness_fixture_test::test]
async fn a_running_native_subagent_reads_the_quota_notice_as_a_user_message() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let rt = &f.service;
    // Only a subscription account has a quota window.
    let entry = rt.registry.get_provider("tiered").unwrap();
    rt.registry.register(ProviderEntry { kind: "chatgpt".into(), ..entry });
    rt.registry.chatgpt.set_test_account("fixture");
    let release = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        release.clone(),
        tool_call_events(
            "child-read",
            "read",
            json!({"path":"missing.txt", "rationale":"inspect a file for the quota notice test"}),
        ),
    ));
    provider.push_med(vec![ModelEvent::TextDelta { text: "wrapped".into() }]);
    provider.push_low(tool_call_events(
        "bg-quota",
        "subagent",
        json!({"name":"scan", "task":"scan", "context":"fresh"}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent continues".into() }]);
    send(&f, &sid, "quota-child-turn").await;
    f.finalized(&sid).await;
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    let requests = || -> Vec<PreparedRequest> {
        provider.requests.lock().unwrap().iter().filter(|r| r.session_id.as_str() == child).cloned().collect()
    };
    f.until("the next request to the model", || requests().len() == 1).await;
    // A blocked task asks a user's reply to be weighed; the notice is no such reply.
    let blocked = harness_context::LedgerNoteEntry {
        id: "child-blocked".into(),
        kind: "progress".into(),
        task_key: Some("scan".into()),
        status: Some("blocked".into()),
        content: json!({"task_id":"scan", "title":"scan", "text":"input missing"}).to_string(),
        evidence_seq: None,
        is_pinned: false,
    };
    harness_runtime::rewind::execute_store_record_note(&rt.store, &SessionId::new(&child), &blocked).unwrap();

    let now = auth::now_ms();
    rt.registry.chatgpt.test_quota().lock().unwrap().observe_usage(
        &json!({"rate_limit":{
            "primary_window":{"used_percent":95,"limit_window_seconds":18000,"reset_at":now / 1000 + 3600}
        }}),
        now,
    );
    let states = |stream: &str| -> Vec<Value> {
        let events = f.events(stream, "provider.warning");
        events.iter().filter(|e| e["code"] == "QUOTA_CHILD_NOTICE").map(|e| e["state"].clone()).collect()
    };
    rt.quota_tick(now).unwrap();
    let actor = rt.registry.bridge_mcp().session_actor(&child).unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        while actor.snapshot().await.unwrap().pending_turns == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the notice waits behind the running step");
    assert!(states(&sid).is_empty(), "a short wait is not reported");
    tokio::time::pause();
    tokio::time::advance(quota_automation::child::WAITING_REPORT_AFTER).await;
    tokio::time::resume();
    f.until("the states of the children", || states(&sid) == ["not_reached"]).await;
    rt.quota_tick(now + 5_000).unwrap();
    assert_eq!(actor.snapshot().await.unwrap().pending_turns, 1, "a waiting notice is not sent twice");
    drop(actor);
    release.notify_one();
    // The paused parent reads the result after the reset, so its card is not there yet.
    f.until("the end of the child", || f.events(&sid, "subagent.completed").pop()).await;
    for stream in [&sid, &child] {
        f.until("the states of the children", || states(stream) == ["not_reached", "told"]).await;
    }

    let requests = requests();
    let [before, after] = &requests[..] else { panic!("{} requests", requests.len()) };
    assert_eq!((&after.system_layers, &after.tools_schema), (&before.system_layers, &before.tools_schema));
    let (kept, added) = after.messages.split_at(before.messages.len());
    assert_eq!(kept, before.messages);
    let last = added.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert!(
        matches!(&last.blocks[..], [Block::Text { text }] if text.starts_with("[Harness] Quota notice")),
        "{last:?}"
    );
    let results: Vec<_> =
        added.iter().flat_map(|m| &m.blocks).filter(|b| matches!(b, Block::ToolResult { .. })).collect();
    assert_eq!(results.len(), 1);
    assert!(!format!("{results:?}").to_lowercase().contains("quota"), "{results:?}");
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn background_subagents_return_before_children_and_wake_parent_with_results() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let release = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        release.clone(),
        vec![
            ModelEvent::TextDelta { text: format!("BACKGROUND_EVIDENCE_42{}", "证".repeat(8_000)) },
            ModelEvent::TextDelta { text: "\nBACKGROUND_FINAL_SENTENCE".into() },
        ],
    ));
    provider.high_scripts.lock().unwrap().push_back(ScriptAction::Wait(Arc::new(tokio::sync::Notify::new()), vec![]));
    provider.push_low(tool_call_events("bg-one", "subagent", json!({"brief":"first", "context":"fresh"})));
    provider.push_low(tool_call_events(
        "bg-two",
        "subagent",
        json!({"brief":"second", "context":"fresh", "tier":"high", "background":true}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_CONTINUED".into() }]);
    send(&f, &sid, "bg-turn").await;
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_CONTINUED");
    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 2);
    assert!(started.iter().all(|item| item["background"] == true));
    let one = started[0]["child_id"].as_str().unwrap();
    let two = started[1]["child_id"].as_str().unwrap();
    assert_ne!(one, two);
    assert_eq!(
        f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["state"] == "running")
            .count(),
        2
    );
    assert!(f.events(&sid, "subagent.completed").is_empty());
    let requests = provider.take_requests();
    assert!(requests.iter().any(|r| has_tool_result(r, "bg-one", &format!("[subagent_id: {one}]"), false)));
    assert!(requests.iter().any(|r| has_tool_result(r, "bg-two", &format!("[subagent_id: {two}]"), false)));

    provider.push_low(tool_call_events("busy-resume", "subagent", json!({"resume":one, "brief":"too early"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_RESUME_REJECTED".into() }]);
    send(&f, &sid, "bg-busy-resume-turn").await;
    f.runs_finish(&sid, 2).await;
    assert!(provider.take_requests().iter().any(|r| has_tool_result(r, "busy-resume", "SUBAGENT_STILL_RUNNING", true)));

    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_WOKE".into() }]);
    release.notify_one();
    f.runs_finish(&sid, 3).await;
    let card = notice(&f, &sid, "succeeded").unwrap();
    assert_eq!(card["notification"]["job_id"], one);
    assert_eq!(card["notification"]["output_truncated"], true);
    let handle = card["notification"]["report_handle"].as_str().unwrap();
    assert!(f
        .service
        .store
        .get_job_notification(card["notification"]["id"].as_str().unwrap())
        .unwrap()
        .unwrap()
        .delivered_at
        .is_some());
    assert!(provider.take_requests().iter().filter(|r| r.session_id.as_str() == sid).any(|r| r
        .messages
        .iter()
        .flat_map(|m| &m.blocks)
        .any(|b| {
            matches!(b, Block::Text { text } if text.contains("<result>BACKGROUND_EVIDENCE_42") && text.contains(one)
                 && text.contains("BACKGROUND_FINAL_SENTENCE</result>") && text.contains(handle))
        })));
    assert_eq!(
        f.service.session_stop_subagent(json!({"session_id":sid,"subagent_id":two})).unwrap()["status"],
        "requested"
    );
    let ended = f
        .until("the end of the child", || {
            f.events(&sid, "subagent.failed").into_iter().find(|e| e["child_id"] == two && e["state"] == "cancelled")
        })
        .await;
    assert_eq!(ended["status"], "interrupted");
    f.shutdown().await;
}

/// Stop on the jobs page used to change only the row: the child kept running and its result was then dropped.
#[harness_fixture_test::test]
async fn stopping_a_subagent_job_stops_the_child_and_reports_to_the_parent() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(Arc::new(tokio::sync::Notify::new()), vec![]));
    provider.push_low(tool_call_events("bg-stop", "subagent", json!({"task":"endless", "context":"fresh"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_CONTINUED".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_WOKE".into() }]);
    send(&f, &sid, "bg-stop-turn").await;
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_CONTINUED");
    let jobs = f.service.job_list(json!({"session_id":sid})).unwrap();
    let job = jobs["jobs"].as_array().unwrap().iter().find(|j| j["kind"] == "subagent").unwrap()["job_id"].clone();
    let reply =
        f.service.job_cancel(&f.admin, command("stop-child-job", json!({"job_id":job,"session_id":sid}))).unwrap();
    assert_eq!(reply["cancelled"], true);
    f.until("the end of the run of the child", || f.service.registry.subagent_runs.lock().unwrap().is_empty()).await;
    let ended = f.until("the end of the child", || f.events(&sid, "subagent.failed").into_iter().next()).await;
    assert_eq!(ended["state"], "cancelled");
    f.until("the notice about the child: interrupted", || notice(&f, &sid, "interrupted")).await;
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn background_subagent_restart_marks_failure_and_same_id_is_resumable() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_med_hang(Arc::new(AtomicBool::new(false)));
    provider.push_low(tool_call_events("lost-bg", "subagent", json!({"brief":"interrupted task", "context":"fresh"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_BEFORE_RESTART".into() }]);
    send(&f, &sid, "before-restart").await;
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_BEFORE_RESTART");
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    f.until("the start of a turn", || !f.events(&child, "run.started").is_empty()).await;
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());

    // Reopen the same durable state without gracefully settling the old child.
    let registry = Arc::new(ProviderRegistry::new(f.service.dispatcher.clone()));
    registry.register(f.service.registry.get_provider("tiered").unwrap());
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_GOT_RESTART_NOTICE".into() }]);
    let restarted = RuntimeService::new(
        f.service.store.clone(),
        f.service.dispatcher.clone(),
        registry,
        f.service.default_bindings.lock().unwrap().clone(),
    )
    .unwrap();
    f.runs_finish(&sid, 2).await;
    let card = notice(&f, &sid, "interrupted").unwrap();
    let recovered = &f.events(&sid, "subagent.failed")[0];
    let dispatched = &f.events(&sid, "subagent.started")[0];
    for key in ["tier", "provider", "model"] {
        assert!(recovered[key].is_string(), "{key}: {recovered}");
        assert_eq!(recovered[key], dispatched[key]);
    }
    assert_eq!(card["notification"]["job_id"], child);
    assert_eq!(
        card["notification"]["summary"],
        "子代理 interrupted-task（interrupted task）已中断：被中断：宿主重启中断了后台子代理；可用名称或 ID 续接。"
    );
    assert!(f
        .service
        .store
        .get_job_notification(card["notification"]["id"].as_str().unwrap())
        .unwrap()
        .unwrap()
        .delivered_at
        .is_some());
    assert_eq!(restarted.session_subagents(json!({"session_id":sid})).unwrap()["items"][0]["state"], "interrupted");
    // Retire the now-obsolete in-memory task before running the resumed child.
    f.service.registry.cancel_subagents(Some(&sid), None).await.unwrap();
    provider.push_med(vec![ModelEvent::TextDelta { text: "RESUMED_RESULT".into() }]);
    provider.push_low(tool_call_events(
        "resume-interrupted",
        "subagent",
        json!({"resume":"interrupted-task","task":"continue"}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_CONTINUED_AFTER_RESTART".into() }]);
    restarted
        .turn_send(
            &f.admin,
            command(
                "resume-after-restart",
                json!({"session_id":sid, "skip_prefetch":true,
        "content":[{"type":"text","text":"resume after restart"}]}),
            ),
        )
        .await
        .unwrap();
    let second = f.until("the notice about the child: succeeded", || notice(&f, &sid, "succeeded")).await;
    assert_eq!(second["notification"]["job_id"], child);
    assert!(second["notification"]["output"].as_str().unwrap().contains("RESUMED_RESULT"));
    assert_eq!(f.events(&sid, "subagent.failed").iter().filter(|e| e["child_id"] == child).count(), 1);
    restarted.shutdown().await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_background_usage_survives_restart_and_final_replaces_live_snapshot() {
    for completes in [false, true] {
        let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
        let script = f._dir.path().join("claude-meter.mjs");
        std::fs::write(&script, r#"
import fs from 'node:fs';
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
const event = (event, data) => emit({type:'event',event,data});
const stream = data => event('stream_message', {session_id:'native-meter',...data});
readline.createInterface({input:process.stdin}).on('line', async line => {
  const r = JSON.parse(line);
  const result = r.op === 'initialize' ? {state:'Idle',selfcheck:{sdk:{available:true},preferred_transport:'sdk',warnings:[]}} : {accepted:true};
  emit({type:'response',id:r.id,ok:true,result});
  if (r.op === 'interrupt') event('state_changed',{to:'Idle'});
  if (r.op !== 'send_turn') return;
  const sample = (id, input, output, text) => stream({type:'assistant',uuid:id,message:{id,model:'claude-meter',
    content:[{type:'text',text}],usage:{input_tokens:input,output_tokens:output}}});
  sample('old', 10, 1, 'OLD');
  event('window_usage', {usage:{input_tokens:10,output_tokens:5}});
  event('window_handoff', {session_id:'native-meter'});
  sample('new', 20, 2, 'CHILD_RESULT');
  if (!String(r.params.prompt).includes('METER_COMPLETE')) return;
  while (!fs.existsSync(new URL('./allow-meter-final',import.meta.url))) await new Promise(r => setTimeout(r, 10));
  stream({type:'result',usage:{input_tokens:30,output_tokens:13},harness_window_result_usage:{input_tokens:20,output_tokens:8}});
  event('state_changed',{to:'Idle'});
});
"#).unwrap();
        let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
            bridge_script: Some(script),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        }));
        f.service.registry.set_claude_bridge(bridge.clone());
        f.service.registry.register(ProviderEntry {
            id: "meter-claude".into(),
            kind: "claude-bridge".into(),
            base_url: "cli://fixture".into(),
            models: vec!["claude-meter".into()],
            has_key: true,
            provider: None,
        });
        f.service
            .tier_set(
                &f.admin,
                command(
                    "meter-med",
                    json!({
                        "scope":"machine","tier":"med",
                        "primary":{"provider_id":"meter-claude","model_id":"claude-meter","default_thinking":"off"},
                    }),
                ),
            )
            .await
            .unwrap();
        let brief = if completes { "METER_COMPLETE" } else { "METER_HANG" };
        provider.push_low(tool_call_events(
            "child-meter",
            "subagent",
            json!({"brief":brief,"context":"fresh","tier":"med"}),
        ));
        provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_WAITING_FOR_CHILD".into() }]);
        send(&f, &sid, "meter-child").await;
        f.finalized(&sid).await;
        let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
        let ledger = || {
            f.service
                .store
                .read_with(|c| {
                    let mut q = c.prepare(
                        "SELECT u.request_key,r.state,u.source,u.input_uncached,u.output_total,
                COALESCE(json_extract(u.native_json,'$.partial'),0) FROM usage u JOIN run r ON r.id=u.run_id
                WHERE r.session_id=?1 AND u.purpose='subagent'",
                    )?;
                    let rows = q.query_map([&sid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<u64>>(3)?,
                            r.get::<_, Option<u64>>(4)?,
                            r.get::<_, bool>(5)?,
                        ))
                    })?;
                    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
                })
                .unwrap()
        };
        f.until("the settled ledger", || {
            (ledger() == [(child.clone(), "uncertain".into(), "reported".into(), Some(30), Some(7), true)])
                .then_some(())
        })
        .await;
        if completes {
            // The keeper can find this actual Claude transport, but its reply receiver
            // and terminal job notification still belong to the admitted child supervisor.
            let live = bridge.hot_active_turns();
            assert!(live.iter().any(|(s, _)| s == &child));
            f.until("the stored end of the turn", || !f.service.hot_user_epilogue_unsettled(&live)).await;
            let blocker = f.service.transient_hot_blocker(&live).await.unwrap().unwrap();
            assert!(
                blocker.starts_with("subagent cannot be hot-migrated: ")
                    && blocker.contains(&format!("session_id={child}"))
                    && blocker.contains("kind=subagent"),
                "{blocker}"
            );
            std::fs::write(f._dir.path().join("allow-meter-final"), b"").unwrap();
            f.until("the end of the child", || !f.events(&sid, "subagent.completed").is_empty()).await;
            assert_eq!(ledger(), [(child.clone(), "succeeded".into(), "reported".into(), Some(30), Some(13), false)]);
        } else {
            let registry = Arc::new(ProviderRegistry::new(f.service.dispatcher.clone()));
            registry.register(f.service.registry.get_provider("tiered").unwrap());
            let restarted = RuntimeService::new(
                f.service.store.clone(),
                f.service.dispatcher.clone(),
                registry,
                f.service.default_bindings.lock().unwrap().clone(),
            )
            .unwrap();
            assert_eq!(ledger(), [(child.clone(), "failed".into(), "reported".into(), Some(30), Some(7), true)]);
            let failed = f.events(&sid, "subagent.failed");
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0]["status"], "interrupted");
            f.service.registry.cancel_subagents(Some(&sid), None).await.unwrap();
            restarted.shutdown().await;
        }
        f.shutdown().await;
        bridge.shutdown(Duration::from_secs(2)).await;
    }
}

#[harness_fixture_test::test]
async fn background_subagent_permission_survives_parent_stop_and_rewind_withdraws_result() {
    let (f, provider, sid) = setup_tiered_fixture("default").await;
    provider.push_low(vec![ModelEvent::TextDelta { text: "rewind anchor".into() }]);
    send(&f, &sid, "bg-rewind-anchor").await;
    assert_eq!(f.finalized(&sid).await["text"], "rewind anchor");
    let handle = f.service.ensure_session(&sid).unwrap();
    let checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    provider.push_med(tool_call_events("bg-write", "write", json!({"path":"bg-approval.txt","content":"approved"})));
    provider.push_med_hang(Arc::new(AtomicBool::new(false)));
    provider.push_low(tool_call_events(
        "request-background",
        "subagent",
        json!({"brief":"needs approval","context":"fresh"}),
    ));
    provider.low_scripts.lock().unwrap().push_back(ScriptAction::Wait(Arc::new(tokio::sync::Notify::new()), vec![]));
    send(&f, &sid, "bg-parent-stopped").await;
    let permission = f.until("the question", || f.events(&sid, "permission.requested").into_iter().next()).await;
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    assert_eq!(permission["background_child_id"], child);
    let run = f.events(&sid, "run.started").last().unwrap()["run_id"].clone();
    f.service
        .turn_interrupt(&f.admin, command("bg-stop-parent", json!({"session_id":sid,"run_id":run})))
        .await
        .unwrap();
    f.runs_finish(&sid, 2).await;
    assert!(f.events(&sid, "permission.resolved").is_empty());
    assert_eq!(f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"][0]["state"], "running");
    f.service
        .permission_reply(
            &f.admin,
            command("bg-approve", json!({"permission_id":permission["permission_id"],"decision":"once"})),
        )
        .unwrap();
    f.until("the file of the child", || f._dir.path().join("data/workspaces/isolated/bg-approval.txt").exists()).await;

    f.service.session_context_mutate(&f.admin, "session.revert", command("bg-rewind", json!({
        "session_id":sid, "expected_seq":f.seq(&sid), "target_checkpoint_id":checkpoint, "mode":"context_only"
    }))).await.unwrap();
    assert_eq!(f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"][0]["state"], "cancelled");
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert!(notice(&f, &sid, "interrupted").is_none());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn files_only_restores_running_child_writes_and_keeps_its_notification() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(vec![ModelEvent::TextDelta { text: "file anchor".into() }]);
    send(&f, &sid, "file-anchor").await;
    f.finalized(&sid).await;
    let handle = f.service.ensure_session(&sid).unwrap();
    let checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    provider.push_low(tool_call_events("bg-writer", "subagent", json!({"brief":"create file","context":"fresh"})));
    provider.push_low(tool_call_events(
        "bg-reader",
        "subagent",
        json!({"brief":"investigate","context":"fresh","allow_write":false,"tier":"high"}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent done".into() }]);
    let release = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        release.clone(),
        tool_call_events("child-create", "write", json!({"path":"bg-created.txt","content":"temporary"})),
    ));
    let reader_cancelled = Arc::new(AtomicBool::new(false));
    let reader_started = Arc::new(AtomicBool::new(false));
    provider
        .high_scripts
        .lock()
        .unwrap()
        .push_back(ScriptAction::Hang { cancelled: reader_cancelled.clone(), started: Some(reader_started.clone()) });
    let cancelled = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));
    provider
        .med_scripts
        .lock()
        .unwrap()
        .push_back(ScriptAction::Hang { cancelled: cancelled.clone(), started: Some(started.clone()) });
    send(&f, &sid, "write-bg-turn").await;
    f.until("the start of the tool", || {
        reader_started.load(Ordering::SeqCst) && f.events(&sid, "run.finished").len() == 2
    })
    .await;
    let noop = f
        .service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "files-only-noop",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":checkpoint,"mode":"files_only"
                }),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(noop.message, "NOTHING_TO_REVERT");
    assert!(
        f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["state"] == "running")
            .count()
            == 2
    );
    release.notify_one();
    f.until("the start of the tool", || started.load(Ordering::SeqCst)).await;
    let disk = f._dir.path().join("data/workspaces/isolated/bg-created.txt");
    assert_eq!(std::fs::read_to_string(&disk).unwrap(), "temporary");
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    assert!(!f.events(&child, "file.change").is_empty());
    let reverted = f
        .service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "files-only-bg",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":checkpoint,"mode":"files_only"
                }),
            ),
        )
        .await
        .unwrap();
    assert!(!disk.exists(), "file was not restored: {reverted}");
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(!reader_cancelled.load(Ordering::SeqCst));
    assert!(f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["readonly"] == true && item["state"] == "running"));
    let card = f.until("the notice about the child: interrupted", || notice(&f, &sid, "interrupted")).await;
    assert_eq!(card["notification"]["job_id"], child);
    let row = f.service.store.get_job_notification(card["notification"]["id"].as_str().unwrap()).unwrap().unwrap();
    assert_ne!(serde_json::from_str::<Value>(&row.payload).unwrap()["withdrawn"], true);
    assert!(f.events(&sid, "context.activated").iter().all(|e| e["reason"] != "revert"));
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn both_reverts_sync_child_files_without_overwriting_external_changes() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(vec![ModelEvent::TextDelta { text: "before child".into() }]);
    send(&f, &sid, "sync-anchor").await;
    f.finalized(&sid).await;
    let checkpoint =
        f.service.ensure_session(&sid).unwrap().context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    provider.push_low(tool_call_events(
        "sync-writer",
        "subagent",
        json!({"background":false,"brief":"write two files","context":"fresh"}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "sync parent done".into() }]);
    for file in ["child-clean.txt", "child-conflict.txt"] {
        provider.push_med(tool_call_events(file, "write", json!({"path":file,"content":"owned"})));
    }
    provider.push_med(vec![ModelEvent::TextDelta { text: "child written".into() }]);
    send(&f, &sid, "sync-write").await;
    f.runs_finish(&sid, 2).await;
    let ws = f._dir.path().join("data/workspaces/isolated");
    assert_eq!(std::fs::read_to_string(ws.join("child-clean.txt")).unwrap(), "owned");
    std::fs::write(ws.join("child-conflict.txt"), "external").unwrap();
    let reverted = f
        .service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "both-sync",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":checkpoint,"mode":"both"
                }),
            ),
        )
        .await
        .unwrap();
    assert!(!ws.join("child-clean.txt").exists(), "{reverted}");
    assert_eq!(std::fs::read_to_string(ws.join("child-conflict.txt")).unwrap(), "external");
    assert_eq!(reverted["file_report"]["conflicts"][0]["path_display"], "child-conflict.txt", "{reverted}");
    assert!(f.events(&sid, "context.activated").iter().any(|e| e["reason"] == "revert"));
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn queued_dispatch_uses_invocation_origin_even_before_its_run_row_exists() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let shared = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let registry = &f.service.registry;
    let seed = |rid: &str| {
        commit_event(
            &f.service.dispatcher,
            &sid,
            "run.started",
            Some(rid),
            json!({"run_id":rid,"tier":"low","backend":"tiered","model":"model-low","thinking":"off"}),
            None,
            auth::now_ms(),
        )
        .unwrap()
    };
    let old = "older-visible-run";
    seed(old);
    let native = RunId::new("actual-native-run");
    let wake = Arc::new(tokio::sync::Notify::new());
    for _ in 0..2 {
        provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(wake.clone(), vec![]));
    }
    let input = json!({"brief":"check invocation origin","context":"fresh"});
    let result = shared
        .execute_in_turn(
            &native,
            CallId::new("queued-native"),
            "subagent".into(),
            input.clone(),
            CancellationToken::new(),
        )
        .await;
    assert!(!result.is_error, "{}", result.output);
    let bridge = "actual-bridge-run";
    let mcp = registry.bridge_mcp();
    mcp.set_bridge_turn(&sid, bridge.into(), &CancellationToken::new(), CancellationToken::new(), None);
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (endpoint, token, _) = mcp.session_env(&sid).unwrap();
    let addr = endpoint.trim_start_matches("http://").trim_end_matches("/mcp/tool");
    let body = json!({"tool":"subagent","arguments":input}).to_string();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(format!("POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let response: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(response["ok"], true, "{response}");
    let origins = f.service.store.read_with(|c| {
        let mut q = c.prepare("SELECT json_extract(spec_json,'$.origin_run_id'),parent_run_id FROM job WHERE session_id=?1 AND kind='subagent' ORDER BY rowid")?;
        let rows = q.query_map([&sid], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)
    }).unwrap();
    assert_eq!(origins, vec![(native.to_string(), None), (bridge.to_owned(), None)]);
    commit_event(
        &f.service.dispatcher,
        &sid,
        "run.finished",
        Some(old),
        json!({"run_id":old,"status":"succeeded"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    seed(native.as_str());
    assert!(
        f.service
            .store
            .read_with(|c| Ok(c.query_row(
                "SELECT COUNT(*) FROM job WHERE session_id=?1 AND parent_run_id=?2",
                (&sid, native.as_str()),
                |r| r.get::<_, u64>(0)
            )?))
            .unwrap()
            == 1
    );
    f.shutdown().await;
}
