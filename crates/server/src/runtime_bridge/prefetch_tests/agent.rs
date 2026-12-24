//! The lookup by a read-only child on the low tier.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_agent_mode_invokes_readonly_low_subagent_and_extracts_outcome_slices() {
    use super::decision_settings_tests::{config, mock};
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    let source = (1..=260)
        .map(
            |i| if i == 220 { "fn crash_here() { panic!(\"bad input\"); }".to_owned() } else { format!("// line {i}") },
        )
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(root.join("src/worker.rs"), &source).unwrap();

    let (url, _hits, _seen, task) = mock(200, 0, 0.9).await;
    let mut cfg = config(url);
    cfg.prefetch_mode = "agent".into();
    cfg.prefetch_subagent_timeout_ms = 30_000;
    f.service.registry.configure_decision(cfg);

    let mut features = HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() };
    features.enable_rationale = false;
    let runner = Arc::new(SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(features.clone())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    ));
    let mut runner_mut = (*runner).clone();
    runner_mut.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    let runner = Arc::new(runner_mut);

    // Step 1: exercise direct read and readonly run_code; Step 2: return a cited conclusion.
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::ToolCall {
            call_id: CallId::new("c1"),
            name: "read".into(),
            input: json!({"path": "src/worker.rs", "start": 215, "end": 225}),
        },
        ModelEvent::ToolCall {
            call_id: CallId::new("c-run-read"),
            name: "run_code".into(),
            input: json!({"code": "return (await h.read('src/worker.rs', {start:219,end:221})).content;"}),
        },
        ModelEvent::ToolCall {
            call_id: CallId::new("c-run-write"),
            name: "run_code".into(),
            input: json!({"code": "await h.write('readonly-should-not-exist.txt', 'forbidden');"}),
        },
        ModelEvent::Usage {
            usage: harness_types::TokenUsage {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_write_tokens: 15,
                reasoning_tokens: None,
                cache_write_known: true,
                cache_write_5m_tokens: Some(5),
                cache_write_1h_tokens: Some(10),
                cache_write_30m_tokens: None,
                cache_write_12h_tokens: None,
                quota_bucket_id: None,
            },
        },
    ]);
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta {
            text: "src/worker.rs:219-221\n摘录：fn crash_here() { panic!(\"bad input\"); }\n判断：第 220 行直接触发了 panic。".into(),
        },
        ModelEvent::Usage {
            usage: harness_types::TokenUsage {
                input_tokens: 150,
                output_tokens: 35,
                cache_read_tokens: 0,
                cache_write_tokens: 15,
                reasoning_tokens: None,
                cache_write_known: true,
                cache_write_5m_tokens: Some(5),
                cache_write_1h_tokens: Some(10),
                cache_write_30m_tokens: None,
                cache_write_12h_tokens: None,
                quota_bucket_id: None,
            },
        },
    ]);

    let model = Arc::new(ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid.clone(),
        workspace_root: root.clone(),
        timings: Default::default(),
        tool_runner: Some(runner),
    });
    assert_eq!(model.total_budget(), Duration::from_millis(35_000));
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let candidates = collect_prefetch_candidates(&root, &[], 64);
    // A clock that stands still: no deadline, whatever the machine does meanwhile.
    let out = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents))
        .with_clock(Arc::new(harness_types::ManualClock::new(0)))
        .run(
            &features,
            &router,
            PrefetchInput {
                input_id: InputId::new("inp_agent"),
                skip_prefetch: false,
                workspace_root: root.clone(),
                ledger_and_notes: String::new(),
                hot_files: candidates,
                recent_text_turns: vec![],
                recent_tool_outputs: vec!["[seq 1 bash failed] panic at src/worker.rs:220".into()],
                user_text: "为什么崩溃了？".into(),
            },
        )
        .await;

    assert!(out.slices.is_empty(), "agent mode injects via harness_notes, not PrefetchedContext slices");
    assert_eq!(out.harness_notes.len(), 1);
    assert_eq!(out.harness_notes[0].0, "harness_runtime");
    assert!(out.harness_notes[0].1.contains("src/worker.rs:219-221"));
    assert_eq!(out.outcome_slices.len(), 1);
    assert_eq!(out.outcome_slices[0].path, "src/worker.rs");
    assert_eq!(out.outcome_slices[0].start_line, 207);
    assert_eq!(out.outcome_slices[0].end_line, 233);
    assert!(out.harness_notes[0].1.contains("由 Harness 运行时从磁盘读取的原文"));
    assert!(out.harness_notes[0].1.contains("220: fn crash_here() { panic!(\"bad input\"); }"));
    let reread = crate::prefetch_outcome::classify(
        &out.outcome_slices,
        &[crate::prefetch_outcome::ObservedRead {
            path: "src/worker.rs".into(),
            start_line: Some(210),
            end_line: Some(230),
        }],
        crate::prefetch_outcome::TurnSignals { final_text: "", tool_inputs: "" },
    );
    assert_eq!(reread.counts.redundant, 1, "a read inside injected context is redundant, not a miss");
    assert_eq!(reread.counts.miss, 0);
    let meta = out.agent_meta.expect("agent_meta");
    assert!(!meta.timed_out);
    assert_eq!(meta.token_usage.as_ref().unwrap().input_tokens, 250);
    assert_eq!(meta.token_usage.as_ref().unwrap().output_tokens, 55);
    f.service.store.read_with(|c| {
        assert_eq!(c.query_row("SELECT count(*),sum(input_uncached),sum(output_total),sum(cache_write_total),sum(cache_write_5m),sum(cache_write_1h) FROM usage WHERE purpose='prefetch'",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,i64>(4)?,r.get::<_,i64>(5)?)))?,(1,250,55,30,10,20));
        assert_eq!(c.query_row("SELECT count(*) FROM usage WHERE purpose='main'",[],|r|r.get::<_,i64>(0))?,0);
        Ok(())
    }).unwrap();

    // Verify subagent request only exposed readonly tools (including restricted run_code) and tier=low.
    let sub_reqs = f.model.requests.lock().unwrap().clone();
    assert_eq!(sub_reqs.len(), 2);
    assert_eq!(sub_reqs[0].tier, Tier::Low);
    let tool_names: Vec<&str> =
        sub_reqs[0].tools_schema["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    // Read-only children can maintain their own ledger, not edit the workspace.
    assert_eq!(
        tool_names,
        vec![
            "read",
            "grep",
            "glob",
            "report_blocker",
            "report_safety_block",
            "session_logs",
            "run_code",
            "context",
            "ledger_append",
            "ledger_read",
            "history"
        ]
    );
    let results: Vec<_> = sub_reqs[1]
        .messages
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|block| {
            if let Block::ToolResult { call_id, content, is_error, .. } = block {
                Some((call_id.as_str(), content.as_str(), *is_error))
            } else {
                None
            }
        })
        .collect();
    assert!(
        results.iter().any(|(id, content, is_error)| *id == "c-run-read" && !is_error && content.contains("panic!")),
        "{results:?}"
    );
    assert!(
        results
            .iter()
            .any(|(id, content, is_error)| *id == "c-run-write" && *is_error && content.contains("PERMISSION_DENIED")),
        "{results:?}"
    );
    assert!(!root.join("readonly-should-not-exist.txt").exists());

    // Verify outcome report includes subagent metadata & counts.
    let report = crate::prefetch_outcome::classify(
        &out.outcome_slices,
        &[],
        crate::prefetch_outcome::TurnSignals {
            final_text: "崩溃原因是 src/worker.rs:220 触发 panic。",
            tool_inputs: "",
        },
    );
    let payload = report.payload_with_meta(
        "inp_agent",
        "run_1",
        "succeeded",
        Some(&crate::prefetch_outcome::PrefetchOutcomeMeta { prefetch_mode: "agent".into(), subagent: Some(meta) }),
    );
    assert_eq!(payload["counts"]["covered_used"], 1);
    assert_eq!(payload["prefetch_mode"], "agent");
    assert_eq!(payload["subagent"]["timed_out"], false);

    task.abort();
    let _ = task.await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prefetch_agent_at_its_limit_returns_its_text_so_far_marked_incomplete() {
    use super::decision_settings_tests::{config, mock, GROWING_LIMITS};
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/slow.rs"), "fn slow_bug() { let x = 1 / 0; }\n").unwrap();

    let (url, _hits, _seen, task) = mock(200, 0, 0.9).await;
    let mut cfg = config(url);
    cfg.prefetch_mode = "agent".into();

    let mut features = HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() };
    features.enable_rationale = false;
    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(features.clone())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    let runner = Arc::new(runner);

    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let candidates = collect_prefetch_candidates(&root, &[], 64);
    // The stream stops after the first text, so the child can only end at its limit.
    let gate = Arc::new(tokio::sync::Notify::new());
    let mut out = None;
    for limit in GROWING_LIMITS {
        cfg.prefetch_subagent_timeout_ms = limit.as_millis() as u64;
        f.service.registry.configure_decision(cfg.clone());
        *f.model.pause_after_first.lock().unwrap() = Some(Arc::clone(&gate));
        *f.model.scripts.lock().unwrap() = [vec![
            ModelEvent::TextDelta { text: "已发现线索：src/slow.rs:1 存在除零风险".into() },
            ModelEvent::TextDelta { text: "never reached".into() },
        ]]
        .into();
        let model = Arc::new(ProviderPrefetchModel {
            registry: f.service.registry.clone(),
            session_id: sid.clone(),
            workspace_root: root.clone(),
            timings: Default::default(),
            tool_runner: Some(runner.clone()),
        });
        let ended = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents))
            .with_clock(Arc::new(harness_types::ManualClock::new(0)))
            .run(
                &features,
                &router,
                PrefetchInput {
                    input_id: InputId::new("inp_timeout"),
                    skip_prefetch: false,
                    workspace_root: root.clone(),
                    ledger_and_notes: String::new(),
                    hot_files: candidates.clone(),
                    recent_text_turns: vec![],
                    recent_tool_outputs: vec![],
                    user_text: "排查 src/slow.rs".into(),
                },
            )
            .await;
        let spoke = ended.agent_meta.as_ref().is_some_and(|meta| meta.partial);
        out = Some(ended);
        if spoke {
            break;
        }
    }
    let out = out.unwrap();

    gate.notify_waiters();
    assert_eq!(out.harness_notes.len(), 1);
    assert!(
        out.harness_notes[0].1.contains("未完成"),
        "must mark partial output as 未完成: {}",
        out.harness_notes[0].1
    );
    assert!(out.harness_notes[0].1.contains("src/slow.rs:1"), "must preserve partial text: {}", out.harness_notes[0].1);
    let meta = out.agent_meta.expect("agent_meta");
    assert!(meta.timed_out);
    assert!(meta.partial);
    assert_eq!(out.outcome_slices.len(), 1);
    assert_eq!(out.outcome_slices[0].path, "src/slow.rs");

    task.abort();
    let _ = task.await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_mode_switches_between_agent_local_and_low_and_unavailable_fallback() {
    use super::decision_settings_tests::{config, mock};
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("source.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let hot = collect_prefetch_candidates(&root, &[], 64);
    let prompt = || PrefetchPrompt {
        target: router.active().clone(),
        ledger_and_notes: String::new(),
        hot_files: hot.clone(),
        recent_text_turns: vec![],
        recent_tool_outputs: vec![],
        user_text: "check beta in source.rs".into(),
    };

    // 1. decision.set switches between agent / local / low + timeout
    let cfg_path = f._dir.path().join("config.json");
    std::fs::write(&cfg_path, r#"{"schema_version":20}"#).unwrap();
    f.service.registry.configure_catalog(cfg_path, vec![]);
    let updated = f
        .service
        .registry
        .decision_set(
            &f.admin,
            json!({
                "config": { "prefetch_mode": "local", "prefetch_subagent_timeout_ms": 25000 }
            }),
        )
        .unwrap();
    assert_eq!(updated["prefetch_mode"], "local");
    assert_eq!(updated["prefetch_subagent_timeout_ms"], 25000);

    // 2. Unavailable decision API: agent -> Pass, local -> local locate, low -> decide_low
    let (bad_url, _hits, _seen, bad_task) = mock(500, 0, 0.9).await;
    let mut cfg = config(bad_url);
    cfg.prefetch_mode = "agent".into();
    f.service.registry.configure_decision(cfg.clone());
    let model = ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid.clone(),
        workspace_root: root.clone(),
        timings: Default::default(),
        tool_runner: None,
    };
    assert!(matches!(model.decide(prompt()).await.unwrap(), PrefetchDecision::Pass));

    cfg.prefetch_mode = "local".into();
    f.service.registry.configure_decision(cfg.clone());
    assert!(matches!(model.decide(prompt()).await.unwrap(), PrefetchDecision::Prefetch { .. }));

    cfg.prefetch_mode = "low".into();
    f.service.registry.configure_decision(cfg);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta {
        text: r#"{"action":"prefetch","slices":[{"path":"source.rs","start_line":1,"end_line":2,"reason":"low fallback"}]}"#.into(),
    }]);
    assert!(
        matches!(model.decide(prompt()).await.unwrap(), PrefetchDecision::Prefetch { ref slices } if slices[0].reason == "low fallback")
    );

    bad_task.abort();
    let _ = bad_task.await;
}
