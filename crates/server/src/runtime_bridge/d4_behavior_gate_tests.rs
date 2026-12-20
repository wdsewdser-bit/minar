use super::w11_review_tests::{command, Fixture};
use super::*;
use harness_runtime::{
    FakeBackend, FakeStepScript, ManualClock, SessionActorConfig, SessionActorHandle,
    TurnRequest,
};
use harness_types::features::AntiSlumpMode;
use harness_types::tiers::TierBindingTarget;
use tokio_util::sync::CancellationToken;

fn create_isolated_session(f: &Fixture, cmd_id: &str, soft_gate: bool, policy_id: &str, enable_rationale: bool, classic_tools: bool) -> String {
    let mut patch = json!({
        "soft_gate": soft_gate,
        "enable_rationale": enable_rationale,
    });
    if classic_tools {
        patch["tool_surface_mode"] = json!("classic_tools");
    }
    f.service
        .session_create(
            &f.admin,
            command(
                cmd_id,
                json!({
                    "workspace_id": "isolated",
                    "policy_id": policy_id,
                    "features_override": patch,
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn find_tool_result_content(req: &PreparedRequest, call_id: &str) -> String {
    for msg in &req.messages {
        for blk in &msg.blocks {
            if let Block::ToolResult { call_id: cid, content, .. } = blk {
                if cid.as_str() == call_id {
                    return content.clone();
                }
            }
        }
    }
    panic!("missing ToolResult for call_id={call_id}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn d4_soft_gate_off_is_byte_for_byte_identical_and_never_constructs_gate() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("alpha.txt"), "needle line 1
line 2
line 3
").unwrap();

    // Baseline sessions with soft_gate=false vs soft_gate=false + other defaults, plus default (soft_gate=true)
    let sid_off = create_isolated_session(&f, "d4-off-1", false, "auto_approve", false, false);
    let sid_off_defaults = f
        .service
        .session_create(
            &f.admin,
            command(
                "d4-off-defaults",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": { "soft_gate": false, "enable_rationale": false }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sid_default = f
        .service
        .session_create(
            &f.admin,
            command(
                "d4-default-on",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": { "enable_rationale": false }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Ensure BehaviorGate was never constructed inside SessionToolRunner when soft_gate=false
    {
        let sessions = f.service.sessions.lock().unwrap();
        for sid in [&sid_off, &sid_off_defaults] {
            let st = sessions.get(sid).unwrap();
            assert!(
                st.session_tool_runner.behavior_gate.lock().unwrap().is_none(),
                "soft_gate=false must never construct BehaviorGate"
            );
        }
    }

    let code = r#"
        const g = await h.grep("needle", { path: "alpha.txt" });
        return { matches: g.matches.length };
    "#;

    for (sid, cid) in [
        (&sid_off, "rc-off"),
        (&sid_off_defaults, "rc-off-2"),
        (&sid_default, "rc-def"),
    ] {
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall {
                call_id: CallId::new(cid),
                name: "run_code".into(),
                input: json!({ "code": code }),
            }],
            vec![ModelEvent::TextDelta { text: "done".into() }],
        ]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("turn-{cid}"),
                    json!({
                        "session_id": sid,
                        "skip_prefetch": true,
                        "content": [{"type": "text", "text": "search alpha"}]
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(f.finalized(sid).await["text"], "done");
    }

    let reqs = f.model.requests.lock().unwrap();
    let req_off = reqs.iter().rfind(|r| r.session_id.as_str() == sid_off).unwrap();
    let req_off_2 = reqs.iter().rfind(|r| r.session_id.as_str() == sid_off_defaults).unwrap();
    let req_def = reqs.iter().rfind(|r| r.session_id.as_str() == sid_default).unwrap();
    let out_off = find_tool_result_content(req_off, "rc-off");
    let out_off_2 = find_tool_result_content(req_off_2, "rc-off-2");
    let out_def = find_tool_result_content(req_def, "rc-def");
    assert_eq!(out_off, out_off_2, "soft_gate=false output must be byte-for-byte identical");
    assert!(!out_off.contains("_harness_hint"));
    assert!(!out_off.contains("[harness_hint:"));
    assert!(out_def.contains("_harness_hint"), "default soft_gate=true must attach hint: {out_def}");

    // Still not constructed when soft_gate=false, but constructed when default (soft_gate=true)
    let sessions = f.service.sessions.lock().unwrap();
    let st_off = sessions.get(&sid_off).unwrap();
    let st_off_2 = sessions.get(&sid_off_defaults).unwrap();
    let st_def = sessions.get(&sid_default).unwrap();
    assert!(st_off.session_tool_runner.behavior_gate.lock().unwrap().is_none());
    assert!(st_off_2.session_tool_runner.behavior_gate.lock().unwrap().is_none());
    assert!(st_def.session_tool_runner.behavior_gate.lock().unwrap().is_some());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn d4_soft_gate_on_consecutive_micro_hint_only_run_code_attaches_hint_only_to_model_view() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("micro.txt"), "alpha
beta
gamma
delta
").unwrap();

    let sid = create_isolated_session(&f, "d4-micro", true, "auto_approve", false, false);

    // Three consecutive MicroHintOnly-triggering run_code calls:
    // 1) single h.grep without context_lines
    // 2) single h.grep without context_lines (different pattern so NoStateChangeRepeat does not trigger)
    // 3) single whole-file h.read without start/end
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("mc-1"),
            name: "run_code".into(),
            input: json!({ "code": r#"const g = await h.grep("alpha", { path: "micro.txt" }); return { n: g.matches.length, has_hint_key: Object.prototype.hasOwnProperty.call(g, "_harness_hint") };"# }),
        }],
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("mc-2"),
            name: "run_code".into(),
            input: json!({ "code": r#"const g = await h.grep("beta", { path: "micro.txt" }); return { n: g.matches.length, has_hint_key: Object.prototype.hasOwnProperty.call(g, "_harness_hint") };"# }),
        }],
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("mc-3"),
            name: "run_code".into(),
            input: json!({ "code": r#"const r = await h.read("micro.txt"); return { lines: r.total_lines, has_hint_key: Object.prototype.hasOwnProperty.call(r, "_harness_hint") };"# }),
        }],
        vec![ModelEvent::TextDelta { text: "micro-done".into() }],
    ]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-micro",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{"type": "text", "text": "inspect micro.txt"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "micro-done");

    let req = f
        .model
        .requests
        .lock()
        .unwrap()
        .iter()
        .rfind(|r| r.session_id.as_str() == sid)
        .unwrap()
        .clone();

    let tool_states = f.events(&sid, "tool.state");
    for cid in ["mc-1", "mc-2", "mc-3"] {
        // 1. model_view contains valid JSON with _harness_hint and MicroHintOnly
        let model_out = find_tool_result_content(&req, cid);
        let parsed: Value = serde_json::from_str(&model_out).expect("model_view must remain valid JSON");
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["value"]["has_hint_key"], false, "run_code JS object must never see _harness_hint");
        assert_eq!(parsed["_harness_hint"]["rule"], "micro_hint_only", "missing hint on {cid}: {model_out}");
        assert!(parsed["_harness_hint"]["message"].as_str().is_some_and(|m| !m.is_empty()));

        // 2. tool.state raw output must NOT contain _harness_hint
        let completed = tool_states
            .iter()
            .find(|e| e["call_id"] == cid && e["state"] == "completed")
            .unwrap();
        let raw_out = completed["output"].as_str().unwrap();
        assert!(!raw_out.contains("_harness_hint"), "tool.state raw output must stay clean: {raw_out}");
    }

    // 3. Replay stability: reconstructed messages preserve exact finalized bytes without double injection
    let replayed = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap();
    for cid in ["mc-1", "mc-2", "mc-3"] {
        let mut found = None;
        for msg in &replayed.window_messages {
            for blk in &msg.blocks {
                if let Block::ToolResult { call_id, content, .. } = blk {
                    if call_id.as_str() == cid {
                        found = Some(content.clone());
                    }
                }
            }
        }
        assert_eq!(found.as_deref(), Some(find_tool_result_content(&req, cid).as_str()));
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn d4_high_context_stall_executes_without_retry_and_isolates_slump() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("target.txt"), "hello world
").unwrap();

    let sid = create_isolated_session(&f, "d4-stall-session", true, "auto_approve", false, false);
    let mut features = HarnessFeatures::ultra_saver();
    features.soft_gate = true;
    features.enable_rationale = false;
    features.enable_anti_slump = true;
    features.anti_slump_mode = AntiSlumpMode::Borrow;

    let features_arc = Arc::new(Mutex::new(features.clone()));
    let policy_arc = Arc::new(Mutex::new("auto_approve".to_owned()));
    let runner = Arc::new(SessionToolRunner::new(
        sid.to_owned(),
        "isolated".to_owned(),
        root.clone(),
        f.service.store.clone(),
        Arc::clone(&features_arc),
        Arc::clone(&policy_arc),
        f.service.dispatcher.clone(),
        Arc::clone(&f.service.permissions),
    ));

    let clock = Arc::new(ManualClock::new(1_000_000));
    let router_cfg = TierRouterConfig {
        session_id: SessionId::new(&sid),
        baseline_tier: Tier::Low,
        tier_bindings: [(Tier::Low, "low-model"), (Tier::Med, "med-model")]
            .into_iter()
            .map(|(tier, model)| TierBindingInfo {
                tier,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("test"),
                    model_id: model.into(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            })
            .collect(),
        enabled_pool: vec![],
    };
    let cfg = SessionActorConfig::new(SessionId::new(&sid), features.clone(), router_cfg)
        .with_clock(clock.clone())
        .with_estimated_window_tokens(95_000);

    let backend = Arc::new(FakeBackend::default());
    // First six calls build the streak; the seventh warns, and the eighth is executed
    // immediately with the advisory that formerly required a retry.
    let mut steps = Vec::new();
    for i in 1..=7 {
        steps.push(FakeStepScript::tool_calls(vec![(
            CallId::new(format!("s-{i}")),
            "run_code".into(),
            json!({ "code": format!("const r = await h.read('target.txt', {{ start: 1, end: 1 }}); return {{ step: {i}, ok: true }};") }),
        )]));
    }
    // Call 8 performs the write on its first invocation.
    steps.push(FakeStepScript::tool_calls(vec![(
        CallId::new("s-8-execute"),
        "run_code".into(),
        json!({ "code": "await h.write('executed_once.txt', 'ran'); return { ran: true };" }),
    )]));
    steps.push(FakeStepScript::text("stall-flow-complete"));
    backend.push_scripts(steps);

    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::clone(&runner)).unwrap();
    let outcome = actor.submit_turn(TurnRequest::new("investigate")).await.unwrap();
    assert_eq!(outcome.assistant_text, "stall-flow-complete");
    // The advisory itself is not a tool failure.
    assert!(outcome.slump_escalations.is_empty(), "advisory must not escalate slump: {:?}", outcome.slump_escalations);
    assert_eq!(outcome.effective_target.tier, Tier::Low);

    assert_eq!(std::fs::read_to_string(root.join("executed_once.txt")).unwrap(), "ran");

    // Verify outputs from recorded requests
    let reqs = backend.recorded_requests();
    let last_req = reqs.last().unwrap();

    let out7: Value = serde_json::from_str(&find_tool_result_content(last_req, "s-7")).unwrap();
    assert_eq!(out7["ok"], true);
    assert_eq!(out7["_harness_hint"]["rule"], "high_context_stall");
    assert_eq!(out7["_harness_hint"]["phase"], "warned");

    let out8: Value = serde_json::from_str(&find_tool_result_content(last_req, "s-8-execute")).unwrap();
    assert_eq!(out8["ok"], true);
    assert_eq!(out8["value"]["ran"], true);
    assert_eq!(out8["_harness_hint"]["rule"], "high_context_stall");
    assert_eq!(out8["_harness_hint"]["phase"], "grace");

    actor.shutdown().await.unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn d4_permission_denied_path_escape_and_invalid_arguments_precede_gate_but_invalid_argsionale_does_not() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("ok.txt"), "ok
").unwrap();

    let sid = create_isolated_session(&f, "d4-perm", true, "deny_unapproved", true, true);
    let runner = {
        let sessions = f.service.sessions.lock().unwrap();
        Arc::clone(&sessions.get(&sid).unwrap().session_tool_runner)
    };
    runner.on_behavior_gate_context(95_000, false);

    // Pre-populate the stall streak; even the escalating run_code must execute.
    for i in 1..=7 {
        let res = runner
            .execute(
                CallId::new(format!("p-{i}")),
                "run_code".into(),
                json!({
                    "code": format!("return {i};"),
                    "rationale": "Read isolated state to advance stall window for gate check."
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(!res.is_error);
    }
    let advised = runner
        .execute(
            CallId::new("p-8"),
            "run_code".into(),
            json!({
                "code": "return 8;",
                "rationale": "Trigger the advisory before testing permission and argument precedence."
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!advised.is_error && !advised.is_behavior_soft_reject());
    let out: Value = serde_json::from_str(&advised.output).unwrap();
    assert_eq!(out["value"], 8);
    assert_eq!(out["_harness_hint"]["phase"], "grace");

    // 1. Invalid arguments still fail before execution.
    let invalid_args = runner
        .execute(
            CallId::new("p-invalid-args"),
            "run_code".into(),
            json!({ "code": 9 }),
            CancellationToken::new(),
        )
        .await;
    assert!(invalid_args.is_error);
    assert!(invalid_args.output.contains("INVALID_ARGUMENT"));

    // 2. Permission denied under deny_unapproved must return PERMISSION_DENIED, never BehaviorSoftReject
    let perm_denied = runner
        .execute(
            CallId::new("p-perm-denied"),
            "write".into(),
            json!({
                "path": "blocked.txt",
                "content": "nope",
                "rationale": "Attempt mutating write under deny_unapproved policy."
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(perm_denied.is_error);
    assert!(perm_denied.output.contains("PERMISSION_DENIED"));
    assert!(!perm_denied.is_behavior_soft_reject());
    assert!(!root.join("blocked.txt").exists());

    // 3. Path escape must return PATH_ESCAPE, never BehaviorSoftReject
    let escape = runner
        .execute(
            CallId::new("p-escape"),
            "read".into(),
            json!({
                "path": "../../outside.txt",
                "rationale": "Attempt path escape read to verify safety check precedence."
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(escape.is_error);
    assert!(escape.output.contains("path escapes workspace root"), "got: {}", escape.output);
    assert!(!escape.is_behavior_soft_reject());

    // 4. run_code still needs no rationale and the advisory cannot bypass inner permissions.
    let retried_ok = runner
        .execute(
            CallId::new("p-retry-ok"),
            "run_code".into(),
            json!({
                "code": "try { await h.write('inner_blocked.txt', 'nope'); return 'unexpected write'; } catch (e) { return e.code; }"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!retried_ok.is_error);
    assert!(!retried_ok.is_behavior_soft_reject());
    let parsed: Value = serde_json::from_str(&retried_ok.output).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["value"], "PERMISSION_DENIED");
    assert!(!root.join("inner_blocked.txt").exists());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn d4_mcp_bridge_path_run_code_shares_behavior_gate_and_isolates_slump() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("bridge.txt"), "bridge line 1
bridge line 2
").unwrap();

    let sid = create_isolated_session(&f, "d4-mcp-bridge", true, "auto_approve", false, false);
    let (endpoint, token, _ws) = f.service.registry.agy_mcp().session_env(&sid).unwrap();
    let runner = {
        let sessions = f.service.sessions.lock().unwrap();
        Arc::clone(&sessions.get(&sid).unwrap().session_tool_runner)
    };
    runner.on_behavior_gate_context(95_000, false);

    let addr = endpoint
        .trim_start_matches("http://")
        .trim_end_matches("/mcp/tool")
        .to_owned();
    let call_mcp = |cid: &str, code: &str| {
        let addr = addr.clone();
        let token = token.clone();
        let body_json = json!({
            "name": "run_code",
            "arguments": { "code": code },
            "call_id": cid,
        })
        .to_string();
        async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
            let req = format!(
                "POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_json}",
                body_json.len()
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let text = String::from_utf8_lossy(&raw).into_owned();
            let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
            let status = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            assert_eq!(status, 200, "unexpected MCP HTTP status: {text}");
            serde_json::from_str::<Value>(body).unwrap()
        }
    };

    // 1..6 via MCP bridge (Claude/AGY bridge loopback): MicroHintOnly hint appears for first 3, then suppressed by cap!
    for i in 1..=6 {
        let body = call_mcp(
            &format!("mcp-{i}"),
            &format!(r#"const r = await h.read("bridge.txt"); return {{ step: {i}, lines: r.total_lines }};"#),
        )
        .await;
        assert_eq!(body["ok"], true);
        let out_json: Value = serde_json::from_str(body["output"].as_str().unwrap()).unwrap();
        if i <= harness_runtime::MICRO_HINT_MAX_PER_SESSION {
            assert_eq!(out_json["_harness_hint"]["rule"], "micro_hint_only");
        } else {
            assert!(
                out_json.get("_harness_hint").is_none(),
                "expected no micro_hint_only after cap on step {i}: {out_json}"
            );
        }
    }

    // 7: HighContextStall Warned over MCP bridge
    let warn_body = call_mcp(
        "mcp-7-warn",
        r#"const r = await h.read("bridge.txt", { start: 1, end: 1 }); return { step: 7 };"#,
    )
    .await;
    let warn_json: Value = serde_json::from_str(warn_body["output"].as_str().unwrap()).unwrap();
    assert_eq!(warn_json["_harness_hint"]["rule"], "high_context_stall");

    // The same write runs on its first call through MCP and returns the advisory.
    let body = call_mcp(
        "mcp-8-execute",
        r#"await h.write("mcp_advised.txt", "ran"); return { step: 8 };"#,
    )
    .await;
    assert_eq!(body["is_error"], false);
    let out: Value = serde_json::from_str(body["output"].as_str().unwrap()).unwrap();
    assert_eq!(out["value"]["step"], 8);
    assert_eq!(out["_harness_hint"]["rule"], "high_context_stall");
    assert_eq!(out["_harness_hint"]["phase"], "grace");
    assert_eq!(std::fs::read_to_string(root.join("mcp_advised.txt")).unwrap(), "ran");

    let completed = f.service.registry.agy_mcp().take_completed(&sid);
    assert!(completed.iter().any(|(_, name, res)| {
        if name != "run_code" || res.is_error || res.is_behavior_soft_reject() { return false; }
        let Ok(result) = serde_json::from_str::<Value>(&res.output) else { return false; };
        result["value"]["step"] == 8 && result["_harness_hint"]["rule"] == "high_context_stall"
    }));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn d4_micro_hint_only_capped_at_three_per_session_and_stall_unaffected() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("cap.txt"), "line1
line2
line3
").unwrap();

    let sid = create_isolated_session(&f, "d4-micro-cap", true, "auto_approve", false, false);

    // Phase 1: 10 consecutive run_code calls that trigger MicroHintOnly (whole-file h.read without start/end).
    // Only the first MICRO_HINT_MAX_PER_SESSION (3) should inject _harness_hint into model_view.
    let mut script = Vec::new();
    for i in 1..=10 {
        script.push(vec![ModelEvent::ToolCall {
            call_id: CallId::new(format!("cap-{i}")),
            name: "run_code".into(),
            input: json!({
                "code": format!(r#"const r = await h.read("cap.txt"); return {{ step: {i}, lines: r.total_lines }};"#)
            }),
        }]);
    }
    script.push(vec![ModelEvent::TextDelta { text: "phase1-done".into() }]);
    f.model.scripts.lock().unwrap().extend(script);

    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-cap-1",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{"type": "text", "text": "read cap.txt repeatedly"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "phase1-done");

    let req1 = f
        .model
        .requests
        .lock()
        .unwrap()
        .iter()
        .rfind(|r| r.session_id.as_str() == sid)
        .unwrap()
        .clone();

    for i in 1..=10 {
        let cid = format!("cap-{i}");
        let model_out = find_tool_result_content(&req1, &cid);
        let parsed: Value = serde_json::from_str(&model_out).expect("model_view must remain valid JSON");
        assert_eq!(parsed["ok"], true);
        if i <= harness_runtime::MICRO_HINT_MAX_PER_SESSION {
            assert_eq!(
                parsed["_harness_hint"]["rule"], "micro_hint_only",
                "expected micro_hint_only on call {i}: {model_out}"
            );
        } else {
            assert!(
                parsed.get("_harness_hint").is_none(),
                "expected no _harness_hint after cap on call {i}: {model_out}"
            );
        }
    }

    // Phase 2: The micro-hint cap must not suppress a separate HighContextStall advisory.
    let runner = {
        let sessions = f.service.sessions.lock().unwrap();
        Arc::clone(&sessions.get(&sid).unwrap().session_tool_runner)
    };
    runner.on_behavior_gate_context(95_000, false);

    // no_write_streak is already 10 (>= 6), so next run_code triggers HighContextStall Warned,
    // and the one after would historically require a retry.
    let warn_res = runner
        .execute(
            CallId::new("stall-warn"),
            "run_code".into(),
            json!({ "code": r#"const r = await h.read("cap.txt", { start: 1, end: 1 }); return { warn: true };"# }),
            CancellationToken::new(),
        )
        .await;
    assert!(!warn_res.is_error);
    let warn_out: Value = serde_json::from_str(&warn_res.output).unwrap();
    assert_eq!(warn_out["_harness_hint"]["rule"], "high_context_stall");
    assert_eq!(warn_out["_harness_hint"]["phase"], "warned");

    let hint_res = runner
        .execute(
            CallId::new("stall-execute"),
            "run_code".into(),
            json!({ "code": r#"await h.write("executed_with_stall_hint.txt", "x"); return { ran: true };"# }),
            CancellationToken::new(),
        )
        .await;
    assert!(!hint_res.is_error, "{}", hint_res.output);
    assert_eq!(std::fs::read_to_string(root.join("executed_with_stall_hint.txt")).unwrap(), "x");
    let hint_out: Value = serde_json::from_str(&hint_res.output).unwrap();
    assert_eq!(hint_out["_harness_hint"]["rule"], "high_context_stall");
    assert_eq!(hint_out["_harness_hint"]["phase"], "grace");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn d4_soft_gate_whole_file_read_only_hints_for_large_files() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("small.txt"), "line 1
line 2
line 3
line 4
").unwrap();
    let large_content: String = (1..=210).map(|i| format!("line {i} payload
")).collect();
    std::fs::write(root.join("large.txt"), large_content).unwrap();

    // 1) Classic read: small file should NOT hint, large file (>200 lines) SHOULD hint
    let sid_classic = f
        .service
        .session_create(
            &f.admin,
            command(
                "d4-classic-read-size",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": {
                        "tool_surface_mode": "classic_tools",
                        "enable_rationale": false
                    }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let classic_runner = {
        let sessions = f.service.sessions.lock().unwrap();
        sessions.get(&sid_classic).unwrap().session_tool_runner.clone()
    };

    let small_res = classic_runner
        .execute(
            CallId::new("cr-small"),
            "read".into(),
            json!({ "path": "small.txt" }),
            CancellationToken::new(),
        )
        .await;
    assert!(!small_res.is_error);
    let small_val: Value = serde_json::from_str(&small_res.output).unwrap();
    assert!(
        small_val.get("_harness_hint").is_none(),
        "small whole-file read must not emit _harness_hint: {}",
        small_res.output
    );

    let large_res = classic_runner
        .execute(
            CallId::new("cr-large"),
            "read".into(),
            json!({ "path": "large.txt" }),
            CancellationToken::new(),
        )
        .await;
    assert!(!large_res.is_error);
    let large_val: Value = serde_json::from_str(&large_res.output).unwrap();
    assert_eq!(
        large_val["_harness_hint"]["rule"],
        "micro_hint_only",
        "large whole-file read must emit micro_hint_only: {}",
        large_res.output
    );

    // 2) run_code h.read: small file should NOT hint, large file SHOULD hint
    let sid_rc = create_isolated_session(&f, "d4-rc-read-size", true, "auto_approve", false, false);
    let rc_runner = {
        let sessions = f.service.sessions.lock().unwrap();
        sessions.get(&sid_rc).unwrap().session_tool_runner.clone()
    };

    let rc_small = rc_runner
        .execute(
            CallId::new("rc-small"),
            "run_code".into(),
            json!({
                "code": r#"
                    await h.grep("line 1", { path: "small.txt", context_lines: 3 });
                    const r = await h.read("small.txt");
                    return { lines: r.total_lines };
                "#
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!rc_small.is_error);
    let rc_small_val: Value = serde_json::from_str(&rc_small.output).unwrap();
    assert!(
        rc_small_val.get("_harness_hint").is_none(),
        "run_code small whole-file h.read must not emit _harness_hint: {}",
        rc_small.output
    );

    let rc_large = rc_runner
        .execute(
            CallId::new("rc-large"),
            "run_code".into(),
            json!({
                "code": r#"
                    await h.grep("line 1", { path: "large.txt", context_lines: 3 });
                    const r = await h.read("large.txt");
                    return { lines: r.total_lines };
                "#
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!rc_large.is_error);
    let rc_large_val: Value = serde_json::from_str(&rc_large.output).unwrap();
    assert_eq!(
        rc_large_val["_harness_hint"]["rule"],
        "micro_hint_only",
        "run_code large whole-file h.read must emit micro_hint_only: {}",
        rc_large.output
    );
}

#[harness_fixture_test::test]
async fn d4_report_exempts_rationale_ignores_behavior_gate_and_persists_text() {
    let f = Fixture::new();
    let sid = create_isolated_session(&f, "c-report", true, "auto_approve", true, false);
    let runner = {
        let sessions = f.service.sessions.lock().unwrap();
        sessions.get(&sid).unwrap().session_tool_runner.clone()
    };
    let gate = runner.behavior_gate.lock().unwrap().clone().expect("soft_gate enabled");

    // Pre-seed no_write_streak = 2
    {
        let mut g = gate.lock().unwrap();
        g.record_no_write_step(&sid);
        g.record_no_write_step(&sid);
        assert_eq!(g.no_write_streak(&sid), 2);
    }

    let res = runner
        .execute(
            CallId::new("call-report-1"),
            "report".into(),
            json!({ "text": "已完成接口排查，接下来修改前端分组。" }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error);
    assert_eq!(res.output, "ok");
    assert_eq!(res.applied_file_changes, 0);
    assert!(res.slump_signal.is_none());
    // no_write_streak must be unchanged (neither incremented nor reset)
    assert_eq!(gate.lock().unwrap().no_write_streak(&sid), 2);
    drop(gate);
    drop(runner);

    // Durable tool.state events (both running and completed) carry arguments.text
    let states: Vec<_> = f
        .events(&sid, "tool.state")
        .into_iter()
        .filter(|e| e["call_id"] == "call-report-1")
        .collect();
    assert_eq!(states.len(), 2);
    assert_eq!(states[0]["state"], "running");
    assert_eq!(
        states[0]["arguments"]["text"],
        "已完成接口排查，接下来修改前端分组。"
    );
    assert_eq!(states[1]["state"], "completed");
    assert_eq!(
        states[1]["arguments"]["text"],
        "已完成接口排查，接下来修改前端分组。"
    );
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn d4_single_write_patch_and_error_calls_never_emit_micro_hint_only() {
    let f = Fixture::new();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("app.js"), "const v = 1;\n").unwrap();
    let sid = create_isolated_session(&f, "d4-no-micro-on-write", true, "auto_approve", false, false);
    let runner = {
        let sessions = f.service.sessions.lock().unwrap();
        sessions.get(&sid).unwrap().session_tool_runner.clone()
    };

    // 1) Single successful h.apply_patch must NOT emit micro_hint_only
    let ok_patch = runner
        .execute(
            CallId::new("patch-ok"),
            "run_code".into(),
            json!({
                "code": r#"return await h.apply_patch("*** Begin Patch\n*** Update File: app.js\n-const v = 1;\n+const v = 2;\n*** End Patch");"#
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!ok_patch.is_error, "patch-ok failed: {}", ok_patch.output);
    let v_ok: Value = serde_json::from_str(&ok_patch.output).unwrap();
    assert!(
        v_ok.get("_harness_hint").is_none(),
        "single h.apply_patch must not emit micro_hint_only: {}",
        ok_patch.output
    );

    // 2) Single failed h.apply_patch must NOT emit micro_hint_only
    let bad_patch = runner
        .execute(
            CallId::new("patch-err"),
            "run_code".into(),
            json!({
                "code": r#"return await h.apply_patch("*** Begin Patch\n*** Update File: app.js\n-const MISSING = 999;\n+const v = 3;\n*** End Patch");"#
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(bad_patch.is_error);
    let v_err: Value = serde_json::from_str(&bad_patch.output).unwrap();
    assert!(
        v_err.get("_harness_hint").is_none(),
        "failed h.apply_patch must not emit micro_hint_only: {}",
        bad_patch.output
    );

    // 3) Single h.write must NOT emit micro_hint_only
    let w_res = runner
        .execute(
            CallId::new("write-ok"),
            "run_code".into(),
            json!({
                "code": r#"return await h.write("new_file.txt", "hello\n");"#
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!w_res.is_error);
    let v_w: Value = serde_json::from_str(&w_res.output).unwrap();
    assert!(
        v_w.get("_harness_hint").is_none(),
        "single h.write must not emit micro_hint_only: {}",
        w_res.output
    );

    drop(runner);
    f.shutdown().await;
}
