//! A finished child goes on with a new task.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_resume_claude_native_restart_and_legacy_fallback() {
    let f = Fixture::new();
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&ws).unwrap();

    let script = f._dir.path().join("claude-resume-mock.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const emit = (x) => console.log(JSON.stringify(x));
let initSessionId = null;
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    initSessionId = p.session_id ?? null;
    emit({ type: 'response', id: r.id, ok: true, result: { state: 'Idle', selfcheck: { sdk: { available: true, resume_session_at_supported: true }, cli: { available: false }, preferred_transport: 'sdk', warnings: [] } } });
    return;
  }
  emit({ type: 'response', id: r.id, ok: true, result: { accepted: true } });
  if (r.op !== 'send_turn') return;
  const env = Object.values(p.mcp_servers)[0].env;
  const prompt = String(p.prompt ?? '');
  if (p.model === 'claude-low') {
    let args;
    const m = prompt.match(/^RESUME:([^:]+):(.*)$/);
    if (m) {
      args = { resume: m[1], background: false, brief: m[2] };
    } else {
      args = { background: false, brief: 'INITIAL_CLAUDE_BRIEF', context: 'fresh', tier: 'med', allow_write: false, trigger_reason: '初轮只读排查' };
    }
    const res = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'call-' + Math.random(), tool: 'subagent', arguments: args }),
    });
    const out = await res.json();
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'p-sess', uuid: 'p-1', message: { content: [{ type: 'text', text: out.output }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'p-sess', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  } else {
    const csid = initSessionId ?? 'claude-native-123';
    const reply = JSON.stringify({ initSessionId, prompt, model: p.model });
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: csid, uuid: 'c-1', message: { content: [{ type: 'text', text: reply }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: csid, is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  }
});
"#).unwrap();

    let register_cb = |service: &RuntimeService, script_path: PathBuf| {
        let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
            bridge_script: Some(script_path),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        }));
        service.registry.set_claude_bridge(bridge.clone());
        service.registry.register(ProviderEntry {
            id: "cb".into(),
            kind: "claude-bridge".into(),
            base_url: "cli://cb".into(),
            models: vec!["claude-low".into(), "claude-med".into()],
            has_key: true,
            provider: None,
        });
        bridge
    };

    let bridge1 = register_cb(&f.service, script.clone());
    bridge1.startup_self_check().await;
    for (tier_s, model, thinking) in
        [("low", "claude-low", ThinkingLevel::Off), ("med", "claude-med", ThinkingLevel::Medium)]
    {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("res-tier-{tier_s}"),
                    json!({
                        "scope": "machine",
                        "tier": tier_s,
                        "primary": { "provider_id": "cb", "model_id": model, "default_thinking": thinking }
                    }),
                ),
            )
            .await
            .unwrap();
    }
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "res-create",
                json!({
                    "workspace_id": "isolated",
                    "baseline_tier": "low",
                    "policy_id": "auto_approve",
                    "features_override": {"enable_rationale": false, "enable_prefetch": false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Turn 1: create initial Claude subagent
    f.service
        .turn_send(
            &f.admin,
            command(
                "res-t1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "INITIAL"}]}),
            ),
        )
        .await
        .unwrap();
    let fin1 = f.finalized(&sid).await;
    let txt1 = fin1["text"].as_str().unwrap();
    let child_id = txt1.rsplit("[subagent_id: ").next().unwrap().trim_end_matches(']').to_owned();
    assert_eq!(
        load_backend_resume(&f.service.store, "claude-bridge", &child_id).unwrap().as_deref(),
        Some("claude-native-123"),
        "native claude_session_id must be persisted for child"
    );

    // Simulate server restart: fresh RuntimeService + empty ClaudeBridge sharing same Store/Dispatcher
    bridge1.shutdown(Duration::from_secs(2)).await;
    let registry2 = Arc::new(ProviderRegistry::new(f.service.dispatcher.clone()));
    let service2 = RuntimeService::new(
        f.service.store.clone(),
        f.service.dispatcher.clone(),
        Arc::clone(&registry2),
        f.service.default_bindings.lock().unwrap().clone(),
    )
    .unwrap();
    let bridge2 = register_cb(&service2, script.clone());
    bridge2.startup_self_check().await;

    // Also alter med tier binding before resume to prove resume inherits original child model!
    service2
        .tier_set(
            &f.admin,
            command(
                "res-tier-med-new",
                json!({
                    "scope": "machine",
                    "tier": "med",
                    "primary": { "provider_id": "cb", "model_id": "claude-low", "default_thinking": "off" }
                }),
            ),
        )
        .await
        .unwrap();

    // Turn 2 after restart: resume the same child_id
    service2
        .turn_send(
            &f.admin,
            command(
                "res-t2",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{"type": "text", "text": format!("RESUME:{child_id}:FOLLOWUP_QUESTION")}]
                }),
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
    let msgs2 = f.events(&sid, "message.finalized");
    let fin2 = msgs2.into_iter().rfind(|m| m["role"] == "assistant" && m["complete"] == true).unwrap();
    let txt2 = fin2["text"].as_str().unwrap();
    assert!(txt2.ends_with(&format!("[subagent_id: {child_id}]")), "{txt2}");
    assert!(!txt2.contains("[subagent_resume_fallback:"), "{txt2}");
    let body2: Value = serde_json::from_str(
        txt2.rsplit_once("\n\n[subagent_dispatch: ").expect("dispatch metadata separates the child answer").0,
    )
    .unwrap();
    assert_eq!(body2["initSessionId"], "claude-native-123");
    assert_eq!(body2["model"], "claude-med", "must inherit original model even if tier changed");
    assert_eq!(body2["prompt"], "FOLLOWUP_QUESTION");

    let subs = service2.session_subagents(json!({"session_id": sid})).unwrap();
    assert_eq!(subs["items"].as_array().unwrap().len(), 1);
    assert_eq!(f.events(&child_id, "run.finished").len(), 2);

    // Pre-upgrade legacy <session>-subagent-<random> without session row / backend_resume
    let legacy_id = format!("{sid}-subagent-legacy999");
    let now = auth::now_ms();
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "subagent.started",
        None,
        json!({
            "call_id": "legacy-call-1",
            "child_id": legacy_id,
            "tier": "med",
            "provider": "cb",
            "model": "claude-med",
            "readonly": true,
            "trigger_reason": "历史遗留子代理",
        }),
        None,
        now,
    );
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        None,
        json!({
            "call_id": "legacy-call-1",
            "name": "subagent",
            "state": "completed",
            "child_id": legacy_id,
            "brief": "检查遗留日志",
            "output": "LEGACY_OUTPUT_EVIDENCE",
        }),
        None,
        now + 1,
    );
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "subagent.completed",
        None,
        json!({
            "call_id": "legacy-call-1",
            "child_id": legacy_id,
            "summary": "LEGACY_SUMMARY_42",
        }),
        None,
        now + 2,
    );

    service2
        .turn_send(
            &f.admin,
            command(
                "res-t3",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{"type": "text", "text": format!("RESUME:{legacy_id}:CONTINUE_LEGACY")}]
                }),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let msgs3 = f.events(&sid, "message.finalized");
    let fin3 = msgs3.into_iter().rfind(|m| m["role"] == "assistant" && m["complete"] == true).unwrap();
    let txt3 = fin3["text"].as_str().unwrap();
    assert!(txt3.contains("[subagent_resume_fallback:"), "legacy fallback must disclose explicitly: {txt3}");
    assert!(txt3.contains(&format!("[subagent_id: {legacy_id}]")), "{txt3}");
    let body3: Value = serde_json::from_str(txt3.split("\n[subagent_resume_fallback:").next().unwrap()).unwrap();
    let sent_prompt = body3["prompt"].as_str().unwrap();
    assert!(sent_prompt.contains("LEGACY_SUMMARY_42") && sent_prompt.contains("CONTINUE_LEGACY"), "{sent_prompt}");
    assert_eq!(body3["model"], "claude-med");

    let subs_after_legacy = service2.session_subagents(json!({"session_id": sid})).unwrap();
    assert_eq!(
        subs_after_legacy["items"].as_array().unwrap().len(),
        2,
        "legacy backfill should create child session row"
    );

    // Production pre-upgrade Claude children had a real bridge-mode row, no
    // api_child settings, and ordinary message/run events on their own stream.
    for (idx, native) in [(4, Some("old-direct-native-ref")), (5, None)] {
        let old_id = format!("{sid}-subagent-old-direct-{idx}");
        let old_run = format!("{old_id}-run-1");
        let settings = || {
            f.service
                .store
                .read_with(|c| {
                    Ok(c.query_row("SELECT settings_json FROM session WHERE id=?1", [&old_id], |r| {
                        r.get::<_, String>(0)
                    })?)
                })
                .map(|raw| serde_json::from_str::<Value>(&raw).unwrap())
                .unwrap()
        };
        sessions::insert_bridge_child_session(
            &f.service.dispatcher,
            &sid,
            &old_id,
            "cb",
            "claude-med",
            Tier::Med,
            ThinkingLevel::Medium,
            &HarnessFeatures::default(),
            sessions::ChildSessionMeta {
                name_base: "old-bridge",
                task_summary: "Old direct body",
                call_id: "old-direct-call",
                trigger: "manual",
                trigger_reason: None,
                brief: "OLD_DIRECT_BRIEF",
                readonly: true,
                automatic: false,
            },
            None,
        )
        .unwrap();
        assert_eq!(settings()["child_mode"], "bridge");
        assert!(settings().get("api_child").is_none());
        for (role, text, run) in
            [("user", "OLD_DIRECT_BRIEF", None), ("assistant", "OLD_DIRECT_REPORT", Some(old_run.as_str()))]
        {
            if run.is_some() {
                append_internal_event(
                    &f.service.dispatcher,
                    &old_id,
                    "run.started",
                    run,
                    json!({"run_id":old_run,"tier":"med","backend":"cb","model":"claude-med","thinking":"medium"}),
                    None,
                    now,
                )
                .unwrap();
            }
            let blob = f.service.store.put_blob(text.as_bytes(), "text/plain").unwrap();
            append_internal_event(
                &f.service.dispatcher,
                &old_id,
                "message.finalized",
                run,
                json!({"message_id":format!("{old_id}-{role}"),"role":role,"content_ref":blob,"text":text,
                    "extracted_notes":[],"finish":"stop","complete":true}),
                None,
                now,
            )
            .unwrap();
        }
        persistence::append_finished_event(
            &f.service.dispatcher,
            &old_id,
            &old_run,
            json!({"run_id":old_run,"status":"succeeded","reason":"completed","pending_input_ids":[]}),
            now,
        )
        .unwrap();
        let replay = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&old_id)).unwrap();
        assert!(
            replay.completed_turns > 0 || !replay.window_messages.is_empty(),
            "must exercise old rows with recoverable events"
        );
        if let Some(native) = native {
            checkpoints::persist_backend_resume(&f.service.store, "claude-bridge", &old_id, native, &old_run);
        }
        service2.turn_send(&f.admin, command(&format!("res-old-direct-{idx}"), json!({
            "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":format!("RESUME:{old_id}:FOLLOWUP_OLD_DIRECT")}]
        }))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < idx {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let text = f
            .events(&sid, "message.finalized")
            .into_iter()
            .rfind(|m| m["role"] == "assistant" && m["complete"] == true)
            .unwrap()["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(text.ends_with(&format!("[subagent_id: {old_id}]")), "{text}");
        let body: Value = serde_json::from_str(
            text.split("\n[subagent_resume_fallback:")
                .next()
                .unwrap()
                .split("\n\n[subagent_dispatch: ")
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["initSessionId"], json!(native));
        if native.is_some() {
            assert_eq!(body["prompt"], "FOLLOWUP_OLD_DIRECT");
            assert!(!text.contains("subagent_resume_fallback"));
        } else {
            let prompt = body["prompt"].as_str().unwrap();
            assert!(
                prompt.contains("OLD_DIRECT_BRIEF")
                    && prompt.contains("OLD_DIRECT_REPORT")
                    && prompt.contains("FOLLOWUP_OLD_DIRECT"),
                "{prompt}"
            );
            assert!(text.contains("native_claude_session_unavailable_reconstructed_from_history"));
        }
        assert_eq!(settings()["api_child"]["native_claude"], true);
        assert_eq!(f.events(&old_id, "run.finished").len(), 2);
    }

    service2.shutdown().await;
    bridge2.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_resume_api_history_and_errors() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let other_sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-other",
                json!({
                    "workspace_id": "isolated",
                    "baseline_tier": "low",
                    "policy_id": "auto_approve",
                    "features_override": {"enable_rationale": false, "enable_prefetch": false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let runner1 = f.service.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    let runner_other = f.service.sessions.lock().unwrap().get(&other_sid).unwrap().session_tool_runner.clone();

    // Unknown ID error
    let err_unknown = runner1
        .execute(
            CallId::new("c-unk"),
            "subagent".into(),
            json!({
                "resume": "nonexistent-subagent-xyz",
                "background": false, "brief": "hello"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(err_unknown.is_error, "{}", err_unknown.output);
    assert!(err_unknown.output.contains("UNKNOWN_SUBAGENT_ID"), "{}", err_unknown.output);

    // 1. Dispatch initial API subagent
    provider.push_med(vec![
        ModelEvent::TextDelta { text: "FIRST_TURN_ANSWER".into() },
        ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
    ]);
    let res1 = runner1
        .execute(
            CallId::new("c-api-1"),
            "subagent".into(),
            json!({
                "background": false, "name": "route-check", "brief": "FIRST_STEP_TASK",
                "context": "fresh",
                "tier": "med",
                "allow_write": false,
                "rationale": "First turn investigation"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res1.is_error, "{}", res1.output);
    let cid = res1.output.rsplit("[subagent_id: ").next().unwrap().trim_end_matches(']').to_owned();

    // Cross-parent reject
    let err_cross = runner_other
        .execute(
            CallId::new("c-cross"),
            "subagent".into(),
            json!({
                "resume": cid,
                "background": false, "brief": "hijack"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(err_cross.is_error, "{}", err_cross.output);
    assert!(err_cross.output.contains("CROSS_PARENT_SUBAGENT_RESUME"), "{}", err_cross.output);

    // 2. Resume by name with a different tier — reuses child_id and reconstructs history.
    let list = || f.service.session_subagents(json!({"session_id":sid,"limit":1})).unwrap();
    assert_eq!(list()["items"][0]["tier"], "med");
    provider.push_high(vec![
        ModelEvent::TextDelta { text: "SECOND_TURN_ANSWER".into() },
        ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
    ]);
    let _ = provider.take_requests();
    let res2 = runner1
        .execute(
            CallId::new("c-api-2"),
            "subagent".into(),
            json!({
                "resume": "route-check", "tier": "high",
                "background": false, "brief": "SECOND_STEP_FOLLOWUP",
                "rationale": "Continue previous API subagent"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res2.is_error, "{}", res2.output);
    assert!(
        res2.output.starts_with("SECOND_TURN_ANSWER") && res2.output.contains(&format!("[subagent_id: {cid}]")),
        "{}",
        res2.output
    );
    assert!(
        !res2.output.contains("[subagent_resume_fallback:"),
        "API resume with history should not fall back: {}",
        res2.output
    );

    let reqs2 = provider.take_requests();
    assert_eq!(reqs2.len(), 1);
    assert_eq!(list()["items"][0]["tier"], "high");
    assert_eq!(list()["items"][0]["model"], "model-high");
    let msgs_text: String = reqs2[0]
        .messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(msgs_text.contains("FIRST_STEP_TASK"), "missing turn 1 user msg: {msgs_text}");
    assert!(msgs_text.contains("FIRST_TURN_ANSWER"), "missing turn 1 assistant msg: {msgs_text}");
    assert!(msgs_text.contains("SECOND_STEP_FOLLOWUP"), "missing turn 2 user msg: {msgs_text}");
    assert_eq!(f.events(&cid, "run.finished").len(), 2);

    // 3. Running subagent resume reject
    let cancelled_flag = Arc::new(AtomicBool::new(false));
    provider.push_med_hang(cancelled_flag.clone());
    let hang_cancel = CancellationToken::new();
    let hang_cancel_clone = hang_cancel.clone();
    let runner_bg = Arc::clone(&runner1);
    let hang_handle = tokio::spawn(async move {
        runner_bg
            .execute(
                CallId::new("c-hang"),
                "subagent".into(),
                json!({
                    "background": false, "brief": "HANG_TASK",
                    "context": "fresh",
                    "tier": "med"
                }),
                hang_cancel_clone,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if !f.service.registry.cache_keepalive.active_subagents.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let hanging_cid =
        f.service.registry.cache_keepalive.active_subagents.lock().unwrap().iter().next().unwrap().clone();
    let err_running = runner1
        .execute(
            CallId::new("c-busy"),
            "subagent".into(),
            json!({
                "resume": hanging_cid,
                "background": false, "brief": "too early"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(err_running.is_error, "{}", err_running.output);
    assert!(err_running.output.contains("SUBAGENT_STILL_RUNNING"), "{}", err_running.output);
    let subs_while_running = f.service.session_subagents(json!({"session_id": sid})).unwrap();
    let h_item = subs_while_running["items"].as_array().unwrap().iter().find(|i| i["child_id"] == hanging_cid).unwrap();
    assert_eq!(h_item["state"], "running", "rejected resume must not corrupt active child state: {h_item}");

    hang_cancel.cancel();
    let _ = hang_handle.await.unwrap();
    drop(runner1);
    drop(runner_other);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_fallback_summary_keeps_the_task_and_the_latest_entries() {
    let f = Fixture::new();
    let chars = |s: &str| s.chars().count();

    // 1. Session events: a long history keeps the first task and the newest entries, in order.
    let sid = f.create();
    let ev = |kind: &str, payload: Value| {
        append_internal_event(&f.service.dispatcher, &sid, kind, Some("r1"), payload, None, auth::now_ms()).unwrap();
    };
    ev(
        "message.finalized",
        json!({"message_id": "m-task", "role": "user", "text": format!("原始任务：修复渲染管线。{}任务结尾", "细节".repeat(1500))}),
    );
    let short_history = build_child_history_fallback_summary(&f.service.store, &sid, &[]);
    assert!(short_history.ends_with("任务结尾"), "the first task gets the same budget in a short history");
    for i in 0..80 {
        ev("tool.state", json!({"state": "running", "name": "run_code", "call_id": format!("c{i}")}));
        ev(
            "tool.state",
            json!({"state": "completed", "name": "run_code", "call_id": format!("c{i}"), "output": format!("第{i}步输出 {}", "结果".repeat(200))}),
        );
    }
    ev("error.recorded", json!({"code": "TIMEOUT", "message_key": "最后一次失败：渲染超时"}));
    let summary = build_child_history_fallback_summary(&f.service.store, &sid, &[]);
    assert!(chars(&summary) <= 8000, "{}", chars(&summary));
    assert!(summary.starts_with("[user] 原始任务：修复渲染管线"), "{summary}");
    assert!(summary.contains("任务结尾\n[… earlier entries omitted …]"), "a 3000-character brief is kept whole");
    assert!(summary.ends_with("[error] 最后一次失败：渲染超时"), "{summary}");
    let gap = summary.find("earlier entries omitted").expect("the cut must be marked");
    let (s78, s79) = (summary.find("第78步输出").unwrap(), summary.find("第79步输出").unwrap());
    assert!(gap < s78 && s78 < s79, "entries stay in time order: {summary}");
    assert!(!summary.contains("第0步输出"));
    assert_eq!(summary.matches("原始任务").count(), 1);

    // 2. A short history is returned whole, without a marker or a repeated first entry.
    let short =
        f.service.session_create(&f.admin, command("create-short", json!({"workspace_id": "isolated"}))).unwrap()
            ["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    for (kind, payload) in [
        ("message.finalized", json!({"message_id": "m1", "role": "user", "text": "小任务"})),
        ("tool.state", json!({"state": "failed", "name": "bash", "call_id": "c", "error": "命令失败"})),
        ("message.finalized", json!({"message_id": "m2", "role": "assistant", "text": "已处理"})),
    ] {
        append_internal_event(&f.service.dispatcher, &short, kind, Some("r1"), payload, None, auth::now_ms()).unwrap();
    }
    assert_eq!(
        build_child_history_fallback_summary(&f.service.store, &short, &[]),
        "[user] 小任务\n[tool:bash] 命令失败\n[assistant] 已处理",
    );

    let huge = f
        .service
        .session_create(&f.admin, command("create-oversized-brief", json!({"workspace_id":"isolated"})))
        .unwrap();
    let huge = huge["session_id"].as_str().unwrap();
    append_internal_event(
        &f.service.dispatcher,
        huge,
        "message.finalized",
        Some("r1"),
        json!({
            "message_id":"huge-brief", "role":"user", "text":format!("任务开头{}尾部验收", "细节".repeat(2_500))
        }),
        None,
        auth::now_ms(),
    )
    .unwrap();
    let summary = build_child_history_fallback_summary(&f.service.store, huge, &[]);
    assert!(summary.starts_with("[user] 任务开头") && summary.contains("omitted") && summary.ends_with("尾部验收"));

    // 3. Legacy parent-stream events go through the same budget.
    let mut legacy = vec![("subagent.started".to_owned(), json!({"trigger_reason": "首个原因"}).to_string(), 1)];
    for i in 0..12 {
        legacy.push((
            "tool.state".to_owned(),
            json!({"brief": format!("第{i}轮任务"), "output": "输出".repeat(900)}).to_string(),
            2 + i,
        ));
    }
    legacy.push(("subagent.failed".to_owned(), json!({"error": "最近失败"}).to_string(), 99));
    let summary = build_child_history_fallback_summary(&f.service.store, "missing-child", &legacy);
    assert!(chars(&summary) <= 8000, "{}", chars(&summary));
    assert!(summary.starts_with("Trigger reason: 首个原因"), "{summary}");
    assert!(summary.ends_with("Previous failure: 最近失败"), "{summary}");
    assert!(
        summary.contains("earlier entries omitted") && summary.contains("第11轮任务") && !summary.contains("第0轮任务"),
        "{summary}"
    );
}
