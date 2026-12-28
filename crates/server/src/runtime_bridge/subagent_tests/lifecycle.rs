//! One child from its start to its report: what it inherits, how it is stopped, and what the parent sees.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_subagent_timeout_cancel_tier_and_parent_permissions() {
    let (f, provider, sid) = setup_tiered_fixture("default").await;

    // 1. Timeout case
    let hung_cancelled = Arc::new(AtomicBool::new(false));
    provider.push_med_hang(hung_cancelled.clone());
    provider.push_low(tool_call_events(
        "to-1",
        "subagent",
        json!({"background": false, "brief": "check slow thing", "context": "fresh", "timeout_ms": 150}),
    ));
    // 2. Explicit tier=high + allow_write=true -> must trigger parent permission request on write!
    provider.push_high(tool_call_events(
        "child-w",
        "write",
        json!({"path": "sub.txt", "content": "from-high-subagent"}),
    ));
    provider.push_high(vec![ModelEvent::TextDelta { text: "wrote sub.txt".into() }]);
    provider.push_low(tool_call_events(
        "hi-1",
        "subagent",
        json!({"background": false, "brief": "write file", "context": "fresh", "tier": "high", "allow_write": true}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent-done".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command("t-perm", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "run subagents"}]})),
        )
        .await
        .unwrap();

    // Wait for permission.requested from child write and reject it (verifying parent policy applies!).
    let perm_id = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(ev) = f.events(&sid, "permission.requested").into_iter().next() {
                break ev["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    f.service
        .permission_reply(&f.admin, command("perm-reject", json!({"permission_id": perm_id, "decision": "reject"})))
        .unwrap();

    let fin = f.finalized(&sid).await;
    assert_eq!(fin["text"], "parent-done");
    assert!(hung_cancelled.load(Ordering::SeqCst), "timed-out subagent must cancel child");
    assert!(
        !f._dir.path().join("data/workspaces/isolated/sub.txt").exists(),
        "rejected parent permission must prevent child write"
    );

    let sub_states: Vec<_> = f.events(&sid, "tool.state").into_iter().filter(|e| e["name"] == "subagent").collect();
    assert!(sub_states.iter().any(|e| e["call_id"] == "to-1"
        && e["state"] == "failed"
        && e["error"].as_str().unwrap().contains("timed out")));
    assert!(sub_states.iter().any(|e| e["call_id"] == "hi-1"
        && e["state"] == "completed"
        && e["tier"] == "high"
        && e["model"] == "model-high"));

    // 3. Parent turn cancellation cancels running subagent cleanly.
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let child_provider_started = Arc::new(AtomicBool::new(false));
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Hang {
        cancelled: cancel_flag.clone(),
        started: Some(child_provider_started.clone()),
    });
    provider.push_low(tool_call_events(
        "can-1",
        "subagent",
        json!({"background": false, "brief": "long wait", "context": "fresh", "timeout_ms": 30000}),
    ));
    f.service
        .turn_send(
            &f.admin,
            command(
                "t-cancel",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "cancel test"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        // The persisted child dispatch is announced before its actor starts the provider.
        // Cancel an actual in-flight request, not the gap before it is launched.
        while !child_provider_started.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let active_run = f.events(&sid, "run.started").last().unwrap()["run_id"].as_str().unwrap().to_owned();
    f.service
        .turn_interrupt(
            &f.admin,
            command("cancel-turn", json!({"session_id": sid, "run_id": active_run, "reason": "user_stop"})),
        )
        .await
        .unwrap();
    f.runs_finish(&sid, 2).await;
    assert!(cancel_flag.load(Ordering::SeqCst), "cancelling parent turn must cancel child subagent");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_api_child_run_code_approval_lands_on_parent() {
    let (f, provider, sid) = setup_tiered_fixture("default").await;
    let ws = f._dir.path().join("data/workspaces/isolated");
    let child_permission_requests = || -> i64 {
        f.service
            .store
            .read_with(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM event WHERE type='permission.requested' AND stream_id<>?1",
                    [&sid],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    };

    // First run: the h.write approval must appear on the parent session; "always" is recorded there.
    provider.push_high(tool_call_events("rc-1", "run_code", json!({"code": "await h.write('rc1.txt', 'one')"})));
    provider.push_high(vec![ModelEvent::TextDelta { text: "wrote rc1".into() }]);
    provider.push_low(tool_call_events(
        "sub-1",
        "subagent",
        json!({"background": false, "brief": "write rc1", "context": "fresh", "tier": "high", "allow_write": true}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent-1".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "t-rc-1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "go"}]}),
            ),
        )
        .await
        .unwrap();
    let perm_id = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(ev) = f.events(&sid, "permission.requested").into_iter().next() {
                break ev["permission_id"].as_str().unwrap().to_owned();
            }
            assert_eq!(
                child_permission_requests(),
                0,
                "a foreground API child's run_code approval must not land on the child stream"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    f.service
        .permission_reply(&f.admin, command("perm-always", json!({"permission_id": perm_id, "decision": "always"})))
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "parent-1");
    assert_eq!(std::fs::read_to_string(ws.join("rc1.txt")).unwrap(), "one");

    // Second run: the parent's always rule covers a new foreground API child, with no new prompt.
    provider.push_high(tool_call_events("rc-2", "run_code", json!({"code": "await h.write('rc2.txt', 'two')"})));
    provider.push_high(vec![ModelEvent::TextDelta { text: "wrote rc2".into() }]);
    provider.push_low(tool_call_events(
        "sub-2",
        "subagent",
        json!({"background": false, "brief": "write rc2", "context": "fresh", "tier": "high", "allow_write": true}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent-2".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "t-rc-2",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "again"}]}),
            ),
        )
        .await
        .unwrap();
    f.runs_finish(&sid, 2).await;
    assert_eq!(std::fs::read_to_string(ws.join("rc2.txt")).unwrap(), "two");
    assert_eq!(f.events(&sid, "permission.requested").len(), 1);
    assert_eq!(child_permission_requests(), 0);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_fork_inherits_exact_system_and_tools_and_child_reports_with_images_but_cannot_nest() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&ws).unwrap();
    let png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89,
    ];
    std::fs::write(ws.join("shot.png"), png).unwrap();
    std::fs::write(ws.join("notes.txt"), "x").unwrap();

    // Unqualified dispatch inherits the exact parent route along with its prefix.
    provider.push_low(tool_call_events(
        "fork-sub-1",
        "subagent",
        json!({ "background": false, "brief": "check repo layout", "allow_write": false }),
    ));
    // Children may now report (with images) but still cannot nest subagents; reports stay in the child stream.
    provider.push_low(vec![
        ModelEvent::ToolCall {
            call_id: CallId::new("child-rep-1"),
            name: "report".into(),
            input: json!({ "text": "CHILD_SECRET_REPORT", "images": ["shot.png"] }),
        },
        ModelEvent::ToolCall {
            call_id: CallId::new("child-rep-bad"),
            name: "report".into(),
            input: json!({ "text": "BAD_REPORT", "images": ["notes.txt"] }),
        },
        ModelEvent::ToolCall {
            call_id: CallId::new("child-sub-1"),
            name: "subagent".into(),
            input: json!({ "brief": "nested" }),
        },
    ]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "FORK_CHILD_DONE".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_DONE".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command("t-fork", json!({ "session_id": sid, "skip_prefetch": true, "content": [{ "type": "text", "text": "delegate" }] })),
        )
        .await
        .unwrap();

    let fin = f.finalized(&sid).await;
    assert_eq!(fin["text"], "PARENT_DONE");

    let reqs = provider.take_requests();
    let parent_req = reqs.iter().find(|r| !r.run_id.as_str().contains("subagent")).unwrap();
    let child_req = reqs.iter().find(|r| r.run_id.as_str().contains("subagent")).unwrap();

    // Byte-for-byte identical system_layers & tools_schema, and same model/tier as parent
    assert_eq!(child_req.system_layers, parent_req.system_layers);
    assert_eq!(child_req.tools_schema, parent_req.tools_schema);
    assert_eq!(child_req.model_id, parent_req.model_id);
    assert_eq!(child_req.tier, parent_req.tier);

    // First user message contains subagent identity declaration and brief
    let first_user = serde_json::to_string(&child_req.messages[0]).unwrap();
    assert!(first_user.contains("你是子代理，不是主代理"));
    assert!(first_user.contains("check repo layout"));

    // Events record context = "fork"
    let started = f.events(&sid, "subagent.started");
    assert_eq!(started[0]["context"], "fork");
    let completed = f.events(&sid, "subagent.completed");
    assert_eq!(completed[0]["context"], "fork");

    // Child's report must NOT appear in parent's tool.state
    let parent_reports: Vec<_> = f.events(&sid, "tool.state").into_iter().filter(|e| e["name"] == "report").collect();
    assert!(parent_reports.is_empty(), "child report must not leak into parent tool.state: {parent_reports:?}");

    let child = started[0]["child_id"].as_str().unwrap().to_owned();
    let child_reports: Vec<_> = f.events(&child, "tool.state").into_iter().filter(|e| e["name"] == "report").collect();
    let done: Vec<_> = child_reports.iter().filter(|e| e["state"] == "completed").collect();
    assert_eq!(done.len(), 1, "only the valid report completes: {child_reports:?}");
    assert_eq!(done[0]["arguments"]["text"], "CHILD_SECRET_REPORT");
    let image = &done[0]["images"][0];
    assert!(image["url"].as_str().unwrap().starts_with(&format!("/api/sessions/{child}/attachments/")), "{image}");
    assert_eq!((image["width"].as_u64(), image["height"].as_u64()), (Some(1), Some(1)));
    let hash = image["blob"]["blake3"].as_str().unwrap().to_owned();
    std::fs::write(ws.join("shot.png"), b"overwritten").unwrap();
    assert_eq!(f.service.store.get_blob(&hash).unwrap().unwrap(), png, "report shows the copied bytes");
    assert!(!child_reports.iter().any(|e| e["call_id"] == "child-rep-bad" && e["state"] == "completed"));
    let child_req_json = serde_json::to_string(&child_req.tools_schema).unwrap();
    assert!(child_req_json.contains("\"report\""), "fork child inherits report");
    let system = serde_json::to_string(&parent_req.system_layers).unwrap();
    assert!(system.contains("REPORT_SPEC"), "main session prompt asks for periodic reports");
}

/// The models of some channels have no tool for reports. What they write before a call is their progress.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_that_sends_no_report_shows_what_it_wrote_before_a_call() {
    let f = Fixture::new();
    let sid = f.create();
    let say = |text: &str| ModelEvent::TextDelta { text: text.into() };
    let call = |id: &str, name: &str, input: Value| ModelEvent::ToolCall {
        call_id: CallId::new(id),
        name: name.into(),
        input,
    };
    let listed = || f.service.session_subagents(json!({"session_id": sid})).unwrap()["items"][0].clone();
    f.model.scripts.lock().unwrap().extend([
        vec![say("Reading the parser."), call("one", "run_code", json!({"code":"return 1;"}))],
        vec![call("two", "run_code", json!({"code":"return 2;"}))],
        vec![say("The parser is fine.")],
    ]);
    let task = json!({"task":"Read the parser", "context":"fresh", "background":false});
    let first = f.subagent(&sid, task).await;
    assert!(!first.is_error, "{}", first.output);
    assert_eq!(listed()["latest_report"]["text"], "Reading the parser.", "{}", listed());

    // Words arrive in pieces, and may be the answer as long as no call follows them.
    let child = listed()["child_id"].as_str().unwrap().to_owned();
    let add = |kind: &str, data: Value| {
        commit_event(&f.service.dispatcher, &child, kind, Some("later"), data, None, auth::now_ms()).unwrap()
    };
    for piece in ["\nNow the ", "printer", "."] {
        add("message.part", json!({"message_id":"later", "kind":"text", "text":piece}));
    }
    assert_eq!(listed()["latest_report"]["text"], "Reading the parser.");
    add("tool.state", json!({"call_id":"later", "name":"run_code", "state":"running"}));
    assert_eq!(listed()["latest_report"]["text"], "Now the printer.");

    f.model.scripts.lock().unwrap().extend([
        vec![say("Once more."), call("three", "report", json!({"text":"Half of it is read."}))],
        vec![say("One more look."), call("four", "run_code", json!({"code":"return 4;"}))],
        vec![say("Still fine.")],
    ]);
    let again = json!({"resume":listed()["child_id"], "task":"Read it again", "background":false});
    let second = f.subagent(&sid, again).await;
    assert!(!second.is_error, "{}", second.output);
    assert_eq!(listed()["latest_report"]["text"], "Half of it is read.", "{}", listed());
}

#[harness_fixture_test::test(start_paused = true)]
async fn subagent_idle_timeout_resets_on_activity_and_fires_on_silence() {
    use futures_util::stream;
    struct PacedStreamProvider;
    impl RequestProvider for PacedStreamProvider {
        fn capabilities(&self) -> RequestCapabilities {
            RequestCapabilities::native_api(0)
        }
        fn prepare(&self, request: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
            Ok(WireRequest {
                provider_id: request.provider_id,
                request_key: "paced".into(),
                model_id: request.model_id,
                payload: json!({}),
                wire_hash: "paced".into(),
                without_pictures: None,
            })
        }
        fn start(
            &self,
            _wire: WireRequest,
            _cancel: CancellationToken,
        ) -> harness_providers::BoxFuture<std::result::Result<harness_providers::ModelStream, ProviderError>> {
            Box::pin(async {
                let s = stream::unfold(0u8, |step| async move {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    match step {
                        0 => Some((Ok(ModelEvent::ReasoningDelta { text: "thinking-1".into() }), 1)),
                        1 => Some((Ok(ModelEvent::ReasoningDelta { text: "thinking-2".into() }), 2)),
                        2 => Some((Ok(ModelEvent::ReasoningDelta { text: "thinking-3".into() }), 3)),
                        3 => Some((Ok(ModelEvent::TextDelta { text: "PACED_OK".into() }), 4)),
                        _ => None,
                    }
                });
                Ok(Box::pin(s) as harness_providers::ModelStream)
            })
        }
    }

    let f = Fixture::new();
    f.service.registry.register(ProviderEntry {
        id: "paced".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["paced-m".into()],
        has_key: true,
        provider: Some(Arc::new(PacedStreamProvider)),
    });
    f.service
        .tier_set(
            &f.admin,
            command(
                "paced-med",
                json!({
                    "scope": "machine",
                    "tier": "med",
                    "primary": { "provider_id": "paced", "model_id": "paced-m", "default_thinking": "low" }
                }),
            ),
        )
        .await
        .unwrap();
    let sid = f
        .service
        .session_create(
            &f.admin,
            command("s-paced", json!({ "workspace_id": "isolated", "policy_id": "auto_approve" })),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let runner = {
        let sessions = f.service.sessions.lock().unwrap();
        sessions.get(&sid).unwrap().session_tool_runner.clone()
    };

    // Total stream duration is 4 * 60ms = 240ms > timeout_ms (140ms), but each event arrives within 60ms (< 140ms)
    let res = runner
        .execute(
            CallId::new("idle-keep"),
            "subagent".into(),
            json!({ "background": false, "brief": "paced stream", "context": "fresh", "tier": "med", "timeout_ms": 140, "rationale": "Verify idle timeout resets on continuous stream activity." }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error, "active stream must reset idle timer and succeed: {}", res.output);
    assert!(res.output.starts_with("PACED_OK") && res.output.contains("[subagent_id: "), "{}", res.output);
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_receives_final_subagent_report_tail_and_can_page_the_full_report() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let prefix = "证".repeat(16_000);
    let conclusion = "
END_OF_SUBAGENT_REPORT";
    provider.push_low(tool_call_events(
        "long-report",
        "subagent",
        json!({"context":"fresh","background":false,"task":"Write report"}),
    ));
    provider.push_med(vec![
        ModelEvent::TextDelta { text: prefix.clone() },
        ModelEvent::TextDelta { text: conclusion.into() },
    ]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_DONE".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "parent-report",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"delegate"}]}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_DONE");
    let requests = provider.take_requests();
    let parent = requests.iter().rev().find(|r| r.session_id.as_str() == sid).unwrap();
    let messages = serde_json::to_string(&parent.messages).unwrap();
    assert!(messages.contains("END_OF_SUBAGENT_REPORT") && messages.contains("output_truncated: true"));
    let terminal = f.events(&sid, "subagent.completed").pop().unwrap();
    assert_eq!(terminal["output_truncated"], true);
    let handle = terminal["report_handle"].as_str().unwrap();
    assert!(messages.contains(handle));
    let mut restored = String::new();
    let mut offset = 0;
    loop {
        let slice = f
            .service
            .store
            .read_evidence_slice_by_handle(harness_store::EvidenceSliceRequest {
                session_id: &sid,
                handle,
                anchor: harness_store::EvidenceAnchor::Head,
                offset,
                limit: Some(8_192),
                caller: "ptc",
                max_handle_bytes: None,
                max_session_bytes: None,
            })
            .unwrap();
        restored.push_str(&slice.text);
        if !slice.has_more {
            break;
        }
        assert!(slice.next_offset > offset);
        offset = slice.next_offset;
    }
    assert_eq!(restored, format!("{prefix}{conclusion}"));
}

#[harness_fixture_test::test(start_paused = true)]
async fn automatic_api_diagnosis_releases_caller_after_one_minute() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let hung = Arc::new(AtomicBool::new(false));
    provider.push_med_hang(hung.clone());
    let start = tokio::time::Instant::now();
    let (result, meta) = runner
        .execute_subagent_detailed(
            CallId::new("automatic-deadline"),
            json!({
                "task":"Diagnose without blocking the main turn", "tier":"med", "automatic":true, "allow_write":false
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(hung.load(Ordering::SeqCst));
    assert!(result.is_error && meta.timed_out, "{}", result.output);
    assert!(start.elapsed() <= Duration::from_secs(61), "{:?}", start.elapsed());
    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_child_writes_only_what_a_resume_needs() {
    let (f, _, sid) = setup_tiered_fixture("default").await;
    let runner = f.service.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    let stored =
        |key: &str| f.service.store.read_with(|c| harness_store::meta::get_raw(c, &format!("{key}:kid"))).unwrap();
    runner.remember_rollover_context("kid", true, Some(" tests pass "));
    assert_eq!(stored("subagent_paused").as_deref(), Some("\"1\""));
    runner.remember_rollover_context("kid", false, None);
    assert_eq!((stored("subagent_paused"), stored("subagent_done_when").as_deref()), (None, Some("\"tests pass\"")));
    // Nothing to keep: the writer is not asked, so a held one does not matter.
    let held = permissions::tests::hold_writer(&f.service.store);
    let (done, quick) = std::sync::mpsc::channel();
    let quiet = runner.clone();
    std::thread::spawn(move || {
        quiet.remember_rollover_context("other", false, Some("  "));
        let _ = done.send(());
    });
    assert!(quick.recv_timeout(Duration::from_secs(30)).is_ok(), "an empty end waited for the writer");
    drop(held);
}
