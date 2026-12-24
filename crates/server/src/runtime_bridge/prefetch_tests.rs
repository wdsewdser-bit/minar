use super::*;

#[test]
fn timing_reports_resolved_path_instead_of_configured_agent_mode() {
    assert_eq!(
        resolved_prefetch_path(
            &Ok(PrefetchDecision::LocalNote { slices: vec![], explicit_files: vec![] }),
            "gemini",
            "agent"
        ),
        "local"
    );
    assert_eq!(resolved_prefetch_path(&Ok(PrefetchDecision::Prefetch { slices: vec![] }), "gemini", "local"), "local");
    assert_eq!(resolved_prefetch_path(&Ok(PrefetchDecision::Pass), "gemini", "agent"), "pass");
    assert_eq!(
        resolved_prefetch_path(&Ok(PrefetchDecision::Skipped { reason: "no files".into() }), "gemini", "agent"),
        "skipped"
    );
    assert_eq!(resolved_prefetch_path(&Err("offline".into()), "gemini", "agent"), "fallback");
    assert_eq!(resolved_prefetch_path(&Ok(PrefetchDecision::Prefetch { slices: vec![] }), "low", "low"), "fallback");
    let t = serde_json::to_value(PrefetchStageTimings {
        prefetch_mode: "agent".into(),
        resolved_path: "local".into(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(t["prefetch_mode"], "agent");
    assert_eq!(t["resolved_path"], "local");
}
use super::w11_review_tests::Fixture;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_collects_real_approved_run_code_traceback_and_message_bodies() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src/jobs")).unwrap();
    std::fs::write(root.join("src/jobs/worker.py"), (1..=260).map(|i| format!("# line {i}\n")).collect::<String>())
        .unwrap();
    let msg = Message {
        id: harness_types::MessageId::new("prior"),
        seq: 1,
        role: Role::User,
        blocks: vec![Block::Text { text: "先运行 python src/jobs/worker.py".into() }],
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    let recent_turns = prefetch_context::prefetch_recent_turns(&[msg]);
    let traceback = "Traceback (most recent call last):\n  File \"D:\\harness-accept-8787\\src\\jobs\\worker.py\", line 252, in dispatch\n    raise RuntimeError('quota exceeded')\nRuntimeError: quota exceeded: total=12 limit=2";
    // Session A gseq 1210: approved execution persists as bash/completed,
    // with failure status and stderr nested inside the output JSON (not state=failed).
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        None,
        json!({"call_id":"session-a-bash","name":"bash","state":"completed","output":json!({"stdout":"","stderr":traceback,"status":"failed","exit_code":1,"timed_out":false}).to_string()}),
        None,
        auth::now_ms(),
    );
    // Also cover API-provider compact tool surfaces which wrap the same result in run_code.
    for (state, output) in [("running", "".to_string()), ("completed", json!({"results":[{"name":"bash","output":{"stdout":"","stderr":traceback,"status":"failed","exit_code":1}}]}).to_string())] {
        append_observed_event(&f.service.dispatcher,&sid,"tool.state",None,json!({"call_id":"approved-run-code","name":"run_code","state":state,"output":output}),None,auth::now_ms());
    }
    let prefetch_context::PrefetchInputs { hot_files: files, recent_turns: turns, tool_outputs: outputs, .. } =
        collect_prefetch_context(&f.service.store, &sid, &root, &[], false, recent_turns);
    assert!(!files.is_empty());
    assert!(turns.join(" ").contains("先运行 python"));
    assert!(!turns.join(" ").contains("blocks"), "must decode Message JSON");
    assert_eq!(outputs.len(), 2);
    assert!(outputs.iter().all(|s| s.contains("Traceback")));
    let coords = prefetch_stack_seeds(&outputs, &["src/jobs/worker.py".into()]);
    assert_eq!(coords.len(), 1);
    assert!(coords[0].start_line <= 252 && coords[0].end_line >= 252);
    assert!(coords[0].start_line > 200);
    assert!(crate::prefetch_outcome::extract_cited_slices_from_conclusion(
        "无法判断；线索窗口 src/jobs/worker.py:1..80",
        &root,
        &["src/jobs/worker.py".into()]
    )
    .is_empty());
    let long = format!("{}{}", "filler".repeat(3000), traceback);
    assert!(prefetch_output_excerpt(&long).contains("line 252"));
    let wrapped = json!({"results":[{"stdout":"filler".repeat(3000),"stderr":traceback}]}).to_string();
    let wrapped_excerpt = prefetch_output_excerpt(&wrapped);
    assert!(!prefetch_stack_seeds(&[wrapped_excerpt], &["src/jobs/worker.py".into()]).is_empty());
}

#[test]
fn prefetch_invalid_citations_reach_runtime_validation_without_basename_remapping() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("source.rs"), "one\ntwo\n").unwrap();
    let coords = crate::prefetch_outcome::extract_cited_slices_from_conclusion(
        "../source.rs:1 missing.rs:9 source.rs:0 source.rs:8-4",
        dir.path(),
        &["source.rs".into()],
    );
    assert_eq!(coords.len(), 4);
    assert_eq!(coords[0].path, "../source.rs");
    assert_eq!(coords[1].path, "missing.rs");
    assert_eq!(coords[2].start_line, 0);
    assert_eq!((coords[3].start_line, coords[3].end_line), (8, 4));
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn skip_rules_only_reject_empty_workset_never_keywords() {
    let f = Fixture::new();
    let sid = f.create();
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let model = ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid,
        workspace_root: f._dir.path().to_owned(),
        timings: Default::default(),
        tool_runner: None,
    };
    let empty_res = model
        .decide(PrefetchPrompt {
            target: router.active().clone(),
            ledger_and_notes: "existing notes".into(),
            hot_files: vec![],
            recent_text_turns: vec![],
            recent_tool_outputs: vec![],
            user_text: "Read source.rs".into(),
        })
        .await
        .unwrap();
    assert!(matches!(empty_res,PrefetchDecision::Skipped{reason} if reason.starts_with("rule:no_source_workset")));
    // With files present, keyword queries like "hello" / "Run python tests" are NOT skipped by keyword rules.
    for query in ["hello", "谢谢，晚安", "Run python tests and report results", "为什么崩溃了"] {
        let prompt = PrefetchPrompt {
            target: router.active().clone(),
            ledger_and_notes: String::new(),
            hot_files: vec![HotFile { path: "source.rs".into(), current_blob_hash: "a".repeat(64) }],
            recent_text_turns: vec![],
            recent_tool_outputs: vec![],
            user_text: query.into(),
        };
        assert!(prefetch_skip_reason(&prompt).is_none(), "keyword rule must not skip {query}");
    }
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn optional_decision_backend_falls_back_to_low_and_batches_scoring_once() {
    use super::decision_settings_tests::{config, mock};
    for mode in ["missing", "invalid", "timeout", "exhausted", "positive", "pass"] {
        let f = Fixture::new();
        let sid = f.create();
        let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
        // 目标行在文件后半部：本地定位必须围绕它取窗口，而不是固定 1..200。
        // The target sits in the second half of the file: local locate must center on it, not 1..200.
        let source = (1..=300)
            .map(|i| {
                if i == 250 {
                    "fn parser_entry() { panic!(\"parser bug\"); }".to_string()
                } else {
                    format!("// filler {i}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(f._dir.path().join("source.rs"), &source).unwrap();
        let (url, hits, seen, task) = mock(
            if mode == "invalid" {
                401
            } else if mode == "exhausted" {
                429
            } else {
                200
            },
            if mode == "timeout" { 800 } else { 0 },
            if mode == "pass" { 0.1 } else { 0.9 },
        )
        .await;
        let mut cfg = config(url);
        cfg.prefetch_mode = if matches!(mode, "positive" | "pass") { "local" } else { "low" }.into();
        if mode == "missing" {
            cfg.api_key_env = "HARNESS_DECISION_MISSING_KEY_UNSET".into();
        }
        f.service.registry.configure_decision(cfg);
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta {
            text:
                r#"{"action":"prefetch","slices":[{"path":"source.rs","start_line":1,"end_line":2,"reason":"needed"}]}"#
                    .into(),
        }]);
        let model = ProviderPrefetchModel {
            registry: f.service.registry.clone(),
            session_id: sid.clone(),
            workspace_root: f._dir.path().to_owned(),
            timings: Default::default(),
            tool_runner: None,
        };
        let decision = model
            .decide(PrefetchPrompt {
                target: router.active().clone(),
                ledger_and_notes: "anchor: parser".into(),
                hot_files: vec![
                    HotFile { path: "source.rs".into(), current_blob_hash: "a".repeat(64) },
                    HotFile { path: "other.rs".into(), current_blob_hash: "b".repeat(64) },
                ],
                recent_text_turns: vec![],
                recent_tool_outputs: vec![],
                user_text: "Read source.rs and diagnose the parser bug".into(),
            })
            .await
            .unwrap();
        if mode == "pass" {
            assert!(matches!(decision, PrefetchDecision::Pass));
            assert_eq!(f.model.scripts.lock().unwrap().len(), 1);
        } else if mode == "positive" {
            assert!(
                matches!(decision,PrefetchDecision::Prefetch{ref slices} if slices[0].path=="source.rs" && slices[0].start_line<=250 && slices[0].end_line>=250),
                "local locate must center on the matched line: {decision:?}"
            );
            assert_eq!(
                f.model.scripts.lock().unwrap().len(),
                1,
                "Gemini ranking must not trigger a second serial low-model call"
            );
        } else {
            assert!(matches!(decision, PrefetchDecision::Prefetch { .. }));
            assert!(f.model.scripts.lock().unwrap().is_empty());
        }
        assert_eq!(hits.load(Ordering::SeqCst), usize::from(mode != "missing"));
        if mode == "positive" {
            assert_eq!(seen.lock().unwrap()["questions"].as_object().unwrap().len(), 4);
        }
        let events = f.events(&sid, "decision.completed");
        assert_eq!(events.iter().filter(|e| e["phase"] == "completed").count(), 1);
        assert_eq!(events.last().unwrap()["fallback"], matches!(mode, "missing" | "invalid" | "timeout" | "exhausted"));
        task.abort();
        let _ = task.await;
    }
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_classifier_exceeding_ten_seconds_is_skipped_and_turn_can_continue() {
    let f = Fixture::new();
    let sid = f.create();
    let script = f._dir.path().join("slow-classifier.mjs");
    let marker = f._dir.path().join("classifier-started");
    std::fs::write(&script, format!(r#"
import readline from 'node:readline';import fs from 'node:fs';
const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({{input:process.stdin}}).on('line',line=>{{
 const r=JSON.parse(line);
 if(r.op==='initialize'){{emit({{type:'response',id:r.id,ok:true,result:{{state:'Idle',selfcheck:{{sdk:{{available:true,resume_session_at_supported:true}},cli:{{available:false}},preferred_transport:'sdk',warnings:[]}}}}}});return;}}
 emit({{type:'response',id:r.id,ok:true,result:{{accepted:true}}}});
 if(r.op!=='send_turn')return;
 fs.writeFileSync({},'called');
 setTimeout(()=>{{
  emit({{type:'event',event:'stream_message',data:{{type:'assistant',session_id:'slow',uuid:'a',message:{{content:[{{type:'text',text:'{{"action":"pass"}}'}}]}}}}}});
  emit({{type:'event',event:'turn_completed',data:{{session_id:'slow',is_error:false}}}});
 }},11500);
}});
"#, serde_json::to_string(&marker).unwrap())).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let model = Arc::new(ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid.clone(),
        workspace_root: f._dir.path().to_owned(),
        timings: Default::default(),
        tool_runner: None,
    });
    assert_eq!(model.decision_budget(router.active()), harness_runtime::prefetch::HARD_TIMEOUT);
    let start = tokio::time::Instant::now();
    let out = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents))
        .run(
            &HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() },
            &router,
            PrefetchInput {
                input_id: InputId::new("slow"),
                skip_prefetch: false,
                workspace_root: f._dir.path().to_owned(),
                ledger_and_notes: String::new(),
                hot_files: vec![HotFile { path: "source.rs".into(), current_blob_hash: "a".repeat(64) }],
                recent_text_turns: vec![],
                recent_tool_outputs: vec![],
                user_text: "inspect source.rs".into(),
                screenshots: vec![],
                main_supports_vision: true,
            },
        )
        .await;
    assert!(marker.exists(), "real CLI transport must have received the classifier request");
    assert!(start.elapsed() >= Duration::from_secs(10));
    assert!(start.elapsed() < Duration::from_millis(11500), "must not await the late CLI reply");
    assert!(
        matches!(out.event, PersistentEvent::PrefetchCompleted { action:harness_types::events::PrefetchAction::Skipped, reason:Some(ref reason), .. } if reason.contains("deadline exceeded"))
    );
    assert!(out.slices.is_empty() && out.harness_notes.is_empty(), "the main turn continues without additions");
    assert!(bridge.claude_session_id(&sid).is_none());
    assert!(f.events(&sid, "message.finalized").is_empty());
    bridge.shutdown(Duration::from_secs(2)).await;
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_low_binding_is_called_in_isolated_toolless_classifier() {
    let f = Fixture::new();
    let sid = f.create();
    let script = f._dir.path().join("classifier.mjs");
    std::fs::write(&script,r#"
import readline from 'node:readline';const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});return;}
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});if(r.op!=='send_turn')return;
 if(p.mcp_servers||p.model!=='one'||p.max_thinking_tokens!==0)throw Error('classifier transport/model/tools mismatch');
 const text='{"action":"prefetch","slices":[{"path":"source.rs","start_line":1,"end_line":2,"reason":"needed"}]}';
 emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'classifier-only',uuid:'anchor',message:{content:[{type:'text',text}]}}});
 emit({type:'event',event:'stream_message',data:{type:'result',is_error:false,result:text}});
 emit({type:'event',event:'turn_completed',data:{session_id:'classifier-only',is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let target = router.active().clone();
    let model = ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid.clone(),
        workspace_root: f._dir.path().to_owned(),
        timings: Default::default(),
        tool_runner: None,
    };
    let decision = tokio::time::timeout(
        Duration::from_secs(30),
        model.decide(PrefetchPrompt {
            target,
            ledger_and_notes: "task active".into(),
            hot_files: vec![HotFile { path: "source.rs".into(), current_blob_hash: "a".repeat(64) }],
            recent_text_turns: vec![],
            recent_tool_outputs: vec![],
            user_text: "inspect source".into(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(decision,PrefetchDecision::Prefetch{slices} if slices[0].path=="source.rs"));
    assert!(bridge.claude_session_id(&sid).is_none(), "classifier must not mutate the main native session");
    assert!(f.events(&sid, "message.finalized").is_empty());
    bridge.shutdown(Duration::from_secs(2)).await;
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn low_locate_setting_keeps_the_legacy_low_model_coordinate_path() {
    use super::decision_settings_tests::{config, mock};
    let f = Fixture::new();
    let sid = f.create();
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let source = (1..=300)
        .map(|i| if i == 250 { "fn parser_entry() {}".to_string() } else { format!("// filler {i}") })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(f._dir.path().join("source.rs"), &source).unwrap();
    let (url, _hits, _seen, task) = mock(200, 0, 0.9).await;
    let mut cfg = config(url);
    cfg.prefetch_mode = "low".into();
    f.service.registry.configure_decision(cfg);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:r#"{"action":"prefetch","slices":[{"path":"source.rs","start_line":3,"end_line":9,"reason":"located by low model"}]}"#.into()}]);
    let model = ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid.clone(),
        workspace_root: f._dir.path().to_owned(),
        timings: Default::default(),
        tool_runner: None,
    };
    let decision = model
        .decide(PrefetchPrompt {
            target: router.active().clone(),
            ledger_and_notes: "anchor: parser".into(),
            hot_files: vec![HotFile { path: "source.rs".into(), current_blob_hash: "a".repeat(64) }],
            recent_text_turns: vec![],
            recent_tool_outputs: vec![],
            user_text: "Read source.rs and diagnose the parser bug".into(),
        })
        .await
        .unwrap();
    assert!(
        matches!(decision,PrefetchDecision::Prefetch{ref slices} if slices.len()==1 && slices[0].start_line==3 && slices[0].end_line==9 && slices[0].reason=="located by low model"),
        "low locate must use the model coordinates: {decision:?}"
    );
    assert!(f.model.scripts.lock().unwrap().is_empty(), "the low model must be called once in low locate mode");
    task.abort();
    let _ = task.await;
}

// 观察缓冲只覆盖真实成功的 read / h.read 调用，并留档工具入参供覆盖判定。
// Observation buffers only see successful read / h.read calls, plus tool arguments for coverage.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_read_tool_calls_are_recorded_for_the_outcome_log() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let body = (1..=60).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    std::fs::write(root.join("source.rs"), &body).unwrap();
    let observations = crate::prefetch_outcome::TurnObservations::default();
    // 关掉 rationale，让测试只关心观察本身。/ Disable rationale so the test only covers observation.
    let mut features = HarnessFeatures::ultra_saver();
    features.enable_rationale = false;
    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(features)),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.attach_observations(observations.clone());
    observations.begin("run");
    let ranged = runner
        .execute(
            CallId::new("r1"),
            "read".into(),
            json!({"path":"source.rs","start":10,"end":20}),
            CancellationToken::new(),
        )
        .await;
    assert!(!ranged.is_error, "{}", ranged.output);
    let whole =
        runner.execute(CallId::new("r2"), "h.read".into(), json!({"path":"source.rs"}), CancellationToken::new()).await;
    assert!(!whole.is_error, "{}", whole.output);
    let missed = runner
        .execute(
            CallId::new("r3"),
            "read".into(),
            json!({"path":"missing.rs","start":1,"end":2}),
            CancellationToken::new(),
        )
        .await;
    assert!(missed.is_error, "a failed read must not be recorded");
    let other = runner
        .execute(
            CallId::new("r4"),
            "grep".into(),
            json!({"pattern":"BudgetLedger","path":"source.rs"}),
            CancellationToken::new(),
        )
        .await;
    assert!(!other.is_error, "{}", other.output);
    let (reads, tool_inputs) = observations.take("run");
    assert_eq!(reads.len(), 2, "only successful read/h.read calls are observed: {reads:?}");
    assert_eq!((reads[0].path.as_str(), reads[0].start_line, reads[0].end_line), ("source.rs", Some(10), Some(20)));
    assert_eq!((reads[1].path.as_str(), reads[1].start_line, reads[1].end_line), ("source.rs", None, None));
    assert!(tool_inputs.contains("BudgetLedger"), "tool arguments must be kept for identifier checks");
    let slices = vec![harness_types::PrefetchedSlice {
        path: "source.rs".into(),
        start_line: 1,
        end_line: 40,
        rev_short: "rev".into(),
        verbatim_lines: String::new(),
        reason: "test".into(),
    }];
    let report = crate::prefetch_outcome::classify(&slices, &reads, crate::prefetch_outcome::TurnSignals::default());
    assert_eq!(
        report.files[0].verdict,
        crate::prefetch_outcome::Verdict::Miss,
        "整文件读取无行号，按越界处理: {report:?}"
    );
}
// 事件只在真的注入了切片时写；未做预取的回合不写。
// The event is written only when slices were injected; no-prefetch turns write nothing.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_outcome_event_is_written_only_for_injected_slices() {
    let f = Fixture::new();
    let sid = f.create();
    let read = |path: &str, start: Option<u32>, end: Option<u32>| crate::prefetch_outcome::ObservedRead {
        path: path.into(),
        start_line: start,
        end_line: end,
    };
    let signals = crate::prefetch_outcome::TurnSignals { final_text: "", tool_inputs: "" };
    let slices = vec![harness_types::PrefetchedSlice {
        path: "source.rs".into(),
        start_line: 1,
        end_line: 40,
        rev_short: "rev".into(),
        verbatim_lines: "fn budget_guard() {}".into(),
        reason: "test".into(),
    }];
    write_prefetch_outcome_with_meta(
        &f.service.dispatcher,
        &sid,
        "inp_1",
        "run_1",
        "succeeded",
        &[],
        &[read("source.rs", Some(1), Some(2))],
        signals,
        None,
    );
    assert!(f.events(&sid, "prefetch.outcome").is_empty(), "no injection means no event");
    write_prefetch_outcome_with_meta(
        &f.service.dispatcher,
        &sid,
        "inp_1",
        "run_1",
        "succeeded",
        &slices,
        &[read("source.rs", Some(5), Some(9)), read("other.rs", None, None)],
        signals,
        None,
    );
    let events = f.events(&sid, "prefetch.outcome");
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event["schema_version"], 2);
    assert_eq!(event["input_id"], "inp_1");
    assert_eq!(event["run_id"], "run_1");
    assert_eq!(event["turn_status"], "succeeded");
    assert_eq!(event["counts"], json!({"covered":0,"covered_used":0,"unused":0,"redundant":1,"miss":0,"miss_file":1}));
    assert_eq!(event["files"][0]["verdict"], "redundant_read");
    assert_eq!(event["miss_files"][0]["path"], "other.rs");
    assert_eq!(event["whole_file_reads"], 1);
    assert!(!event["notes"].as_array().unwrap().is_empty());
    // 没读、回答引用了切片行号：记 covered_used；什么都没读也没引用：只记 unused。
    // No re-read but the answer cites a slice line → covered_used; otherwise unused.
    write_prefetch_outcome_with_meta(
        &f.service.dispatcher,
        &sid,
        "inp_2",
        "run_2",
        "succeeded",
        &slices,
        &[],
        crate::prefetch_outcome::TurnSignals { final_text: "see source.rs:12", tool_inputs: "" },
        None,
    );
    write_prefetch_outcome_with_meta(
        &f.service.dispatcher,
        &sid,
        "inp_3",
        "run_3",
        "failed",
        &slices,
        &[],
        signals,
        None,
    );
    let events = f.events(&sid, "prefetch.outcome");
    assert_eq!(events.len(), 3);
    assert_eq!(events[1]["counts"]["covered_used"], 1);
    assert_eq!(events[1]["counts"]["covered"], 1);
    assert_eq!(events[1]["files"][0]["line_reference"], true);
    assert_eq!(events[2]["counts"]["unused"], 1);
    assert_eq!(events[2]["counts"]["covered"], 0);
    assert_eq!(events[2]["turn_status"], "failed");
}

#[test]
fn brief_assembly_includes_user_turns_errors_ledger_candidates_and_seed_clues() {
    let prompt = PrefetchPrompt {
        target: harness_runtime::ResolvedModelTarget {
            provider_id: ProviderId::new("mock"),
            model_id: "low-m".into(),
            alias: None,
            tier: Tier::Low,
            thinking: ThinkingLevel::Off,
        },
        ledger_and_notes: "[constraint] Do not mutate config".into(),
        hot_files: vec![HotFile {
            path: "src/worker.py".into(),
            current_blob_hash: "a".repeat(64),
        }],
        recent_text_turns: vec!["请跑一下 worker".into()],
        recent_tool_outputs: vec![
            "[seq 12 bash failed ERROR=EXIT_1]\nTraceback (most recent call last):\n  File \"src/worker.py\", line 220, in run_job\n    raise RuntimeError(\"boom\")".into(),
        ],
        user_text: "为什么崩溃了？".into(),
    };
    let ranked = vec![(0.92, "src/worker.py".to_owned())];
    let seeds = vec![(
        SliceCoordinate { path: "src/worker.py".into(), start_line: 200, end_line: 230, reason: "seed".into() },
        "def run_job():\n    raise RuntimeError(\"boom\")".to_owned(),
    )];
    let brief = build_prefetch_agent_brief(&prompt, &ranked, &seeds);
    assert!(brief.contains("为什么崩溃了？"));
    assert!(brief.contains("请跑一下 worker"));
    assert!(brief.contains("Traceback"));
    assert!(brief.contains("line 220"));
    assert!(brief.contains("[constraint] Do not mutate config"));
    assert!(brief.contains("src/worker.py (score=0.92)"));
    assert!(brief.contains("仅作线索，勿直接当成结论"));
    assert!(brief.contains("文件:行号"));
    assert!(brief.contains("摘录"));
    assert!(brief.contains("判断"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn recursive_candidate_collection_supports_git_nested_session_files_and_cap() {
    let f = Fixture::new();
    let dir = f._dir.path();
    let run_git = |args: &[&str]| {
        let out = harness_process::command("git").arg("-C").arg(dir).args(args).output().expect("git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    std::fs::create_dir_all(dir.join("src/deep/nested")).unwrap();
    for i in 0..80 {
        std::fs::write(dir.join(format!("src/deep/file_{i:02}.rs")), format!("fn f_{i}() {{}}\n")).unwrap();
    }
    std::fs::write(dir.join("src/deep/nested/crash.rs"), "pub fn crash_entry() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let sid = f.create();
    let collect = |explicit| collect_prefetch_context(&f.service.store, &sid, dir, &[], explicit, vec![]).hot_files;
    assert!(collect(false).is_empty(), "git ls-files alone is not a session workset");
    assert!(!collect(true).is_empty(), "explicit locations still need the git index");

    // Add a session-touched untracked file; it must appear first and nested files must be found.
    std::fs::write(dir.join("src/deep/session_only.rs"), "pub fn touched() {}\n").unwrap();
    let collected = collect_prefetch_candidates(
        dir,
        &["./src/deep/session_only.rs".to_owned(), "src/deep/nested/crash.rs".to_owned()],
        64,
    );
    assert_eq!(collected.len(), 64, "must respect candidate limit");
    assert_eq!(collected[0].path, "src/deep/session_only.rs", "session touched file comes first");
    assert!(collected.iter().any(|h| h.path == "src/deep/nested/crash.rs"), "nested git file must be collected");

    // Non-git fallback also collects recursively beyond 16 root files.
    let nongit = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(nongit.path().join("sub/dir")).unwrap();
    for i in 0..20 {
        std::fs::write(nongit.path().join(format!("root_{i}.txt")), "x").unwrap();
    }
    std::fs::write(nongit.path().join("sub/dir/target.rs"), "fn target() {}").unwrap();
    let fallback_collected = collect_prefetch_candidates(nongit.path(), &[], 64);
    assert!(fallback_collected.iter().any(|h| h.path == "sub/dir/target.rs"));
}

/// Without git nothing else keeps the libraries of a virtual environment out of the list.
#[test]
fn installed_packages_and_build_output_are_no_candidates_without_git() {
    let dir = tempfile::tempdir().unwrap();
    for path in ["src/main.py", ".venv/lib/site.py", "node_modules/pkg/index.js", "target/build.rs", "dist/app.js"] {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }
    let found = collect_prefetch_candidates(dir.path(), &[], 64).into_iter().map(|f| f.path);
    assert_eq!(found.collect::<Vec<_>>(), ["src/main.py"]);
}

/// `git ls-files` is sorted, so the file of a traceback can be anywhere in the list.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_traceback_finds_its_file_in_a_repository_of_any_size() {
    let f = Fixture::new();
    let sid = f.create();
    let repo = tempfile::tempdir().unwrap();
    let write = |name: &str, body: &str| {
        let path = repo.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    };
    (0..600).for_each(|i| write(&format!("a/{i:03}.py"), "x\n"));
    write("web/jobs/worker.py", &"# line\n".repeat(300));
    for args in [&["init"][..], &["add", "."]] {
        let out = harness_process::command("git").arg("-C").arg(repo.path()).args(args).output().expect("git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let traceback = "Traceback (most recent call last):\n  File \"/srv/app/web/jobs/worker.py\", line 252, in run\nRuntimeError: quota exceeded";
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        None,
        json!({"call_id":"run","name":"bash","state":"completed","output":json!({"stderr":traceback,"exit_code":1}).to_string()}),
        None,
        auth::now_ms(),
    );
    let inputs = collect_prefetch_context(&f.service.store, &sid, repo.path(), &[], false, vec![]);
    let paths: Vec<_> = inputs.hot_files.into_iter().map(|file| file.path).collect();
    assert_eq!(paths.first().map(String::as_str), Some("web/jobs/worker.py"));
    assert_eq!(paths.len(), 64, "the candidates stay limited");
    assert_eq!(prefetch_stack_seeds(&inputs.tool_outputs, &paths).len(), 1);
}

#[test]
fn prefetch_reads_a_candidate_again_only_after_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    let write = |text: &str, time| {
        std::fs::write(&path, text).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
    };
    let hash = || collect_prefetch_candidates(dir.path(), &["a.txt".into()], 1).remove(0).current_blob_hash;
    // Ahead of the clock, so that it stays "just changed" however slow this machine is.
    let now = std::time::SystemTime::now() + Duration::from_secs(3600);
    let hour_ago = now - Duration::from_secs(2 * 3600);
    write("one", hour_ago);
    let one = hash();
    write("two", hour_ago);
    assert_eq!(hash(), one, "the same size and time: the file is not read");
    write("two", hour_ago + Duration::from_secs(1));
    assert_ne!(hash(), one);

    write("one", now);
    assert_eq!(hash(), one);
    write("two", now);
    assert_ne!(hash(), one, "a file that has just changed can change again within one tick of the file clock");
}

/// Reading the candidates can take long, and every session shares the async workers.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_lookup_reads_files_off_the_async_worker() {
    use futures_util::FutureExt;
    let f = Fixture::new();
    let sid = f.create();
    let root = f._dir.path().to_owned();
    std::fs::write(root.join("worker.rs"), "// line\n".repeat(60)).unwrap();
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let model = ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid,
        workspace_root: root,
        timings: Default::default(),
        tool_runner: None,
    };
    let prompt = PrefetchPrompt {
        target: router.active().clone(),
        ledger_and_notes: String::new(),
        hot_files: vec![],
        recent_text_turns: vec![],
        recent_tool_outputs: vec![],
        user_text: "worker.rs:40-44".into(),
    };
    let mut decision = Box::pin(model.decision_or_low(prompt));
    assert!(decision.as_mut().now_or_never().is_none(), "the files were read on the async worker");
    let Ok(PrefetchDecision::LocalNote { slices, .. }) = decision.await else { panic!("nothing was found") };
    assert_eq!((slices[0].path.as_str(), slices[0].start_line), ("worker.rs", 40));
}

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
    let out = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents))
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
                screenshots: vec![],
                main_supports_vision: true,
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
    let sub_reqs = f.model.requests.lock().unwrap();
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
async fn prefetch_agent_timeout_returns_partial_results_marked_incomplete_and_uses_30s_budget() {
    use super::decision_settings_tests::{config, mock};
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/slow.rs"), "fn slow_bug() { let x = 1 / 0; }\n").unwrap();

    let (url, _hits, _seen, task) = mock(200, 0, 0.9).await;
    let mut cfg = config(url);
    cfg.prefetch_mode = "agent".into();
    cfg.prefetch_subagent_timeout_ms = 200;
    f.service.registry.configure_decision(cfg);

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

    // Pause stream after emitting a partial text delta so the subagent hits timeout_ms = 200.
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(Arc::clone(&gate));
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "已发现线索：src/slow.rs:1 存在除零风险".into() },
        ModelEvent::TextDelta { text: "never reached".into() },
    ]);

    let model = Arc::new(ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid.clone(),
        workspace_root: root.clone(),
        timings: Default::default(),
        tool_runner: Some(runner),
    });
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let candidates = collect_prefetch_candidates(&root, &[], 64);
    let out = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents))
        .run(
            &features,
            &router,
            PrefetchInput {
                input_id: InputId::new("inp_timeout"),
                skip_prefetch: false,
                workspace_root: root,
                ledger_and_notes: String::new(),
                hot_files: candidates,
                recent_text_turns: vec![],
                recent_tool_outputs: vec![],
                user_text: "排查 src/slow.rs".into(),
                screenshots: vec![],
                main_supports_vision: true,
            },
        )
        .await;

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

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_harness_note_is_injected_at_tail_without_mutating_cached_prefix() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();

    // Turn 1 establishes cached conversation prefix.
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "turn 1 reply".into() }]);
    let r1 = handle.submit_turn(TurnRequest::new("hello turn 1")).await.unwrap();
    assert_eq!(r1.assistant_text, "turn 1 reply");

    // Turn 2 attaches a prefetch agent HarnessNote.
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "adopted finding".into() }]);
    let r2 = handle
        .submit_turn(
            TurnRequest::new("为什么崩溃了？")
                .with_harness_notes(vec![("harness_runtime".into(), "src/app.rs:210-215 panic root cause".into())]),
        )
        .await
        .unwrap();
    assert_eq!(r2.assistant_text, "adopted finding");

    let reqs = f.model.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let req1 = &reqs[0];
    let req2 = &reqs[1];
    // System prefix and Turn 1 messages stay byte-for-byte identical in Turn 2's prefix.
    assert_eq!(req1.system_layers, req2.system_layers);
    assert_eq!(req1.tools_schema, req2.tools_schema);
    assert_eq!(req2.messages[0].id, req1.messages[0].id);
    assert_eq!(req2.messages[0].role, req1.messages[0].role);
    assert_eq!(req2.messages[0].blocks, req1.messages[0].blocks);
    assert_eq!(req2.messages[1].role, Role::Assistant);
    assert_eq!(req2.messages[2].role, Role::User);
    assert!(matches!(&req2.messages[2].blocks[0], Block::Text { text } if text == "为什么崩溃了？"));
    // Tail message carries Block::HarnessNote.
    let tail = req2.messages.last().unwrap();
    assert_eq!(tail.role, Role::User);
    assert!(
        matches!(&tail.blocks[0], Block::HarnessNote { source, text } if source == "harness_runtime" && text.contains("src/app.rs:210-215"))
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_logs_tool_returns_recent_errors_and_tool_outputs() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        None,
        json!({
            "call_id": "bash_1",
            "name": "bash",
            "state": "failed",
            "error": "EXIT_1",
            "output": "Traceback: src/app.py:210 ZeroDivisionError",
        }),
        None,
        auth::now_ms(),
    );
    let mut features = HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() };
    features.enable_rationale = false;
    let runner = SessionToolRunner::new(
        sid,
        "isolated".into(),
        root,
        f.service.store.clone(),
        Arc::new(Mutex::new(features)),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let res = runner
        .execute(
            CallId::new("log_1"),
            "session_logs".into(),
            json!({"only_errors": true, "limit": 10}),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error, "{}", res.output);
    assert!(res.output.contains("ZeroDivisionError"));
    assert!(res.output.contains("src/app.py:210"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_tier_and_prefetch_share_exactly_one_batched_api_request() {
    use harness_providers::decision::{DecisionConfig, DecisionResult};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut raw = Vec::new();
        loop {
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(at) = raw.windows(4).position(|s| s == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..at]);
                let length = head
                    .lines()
                    .find_map(|l| {
                        l.to_lowercase().strip_prefix("content-length:").and_then(|n| n.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if raw.len() >= at + 4 + length {
                    break;
                }
            }
        }
        count.fetch_add(1, Ordering::SeqCst);
        let at = raw.windows(4).position(|s| s == b"\r\n\r\n").unwrap() + 4;
        let body: Value = serde_json::from_slice(&raw[at..]).unwrap();
        assert!(!body["input"].as_str().unwrap().contains("DO_NOT_DUPLICATE_PREVIOUS_ASSISTANT"));
        assert_eq!(body["questions"]["tier"]["type"], "choice");
        assert_eq!(body["questions"]["confidence"]["type"], "noul");
        assert!(body["questions"]["prefetch"].is_object());
        assert!(body["questions"]["file_0"].is_object());
        let response=json!({"answers":{"prefetch":{"type":"noul","noul":0.1},"tier":{"type":"choice","choice":"up"},"confidence":{"type":"noul","noul":0.9},"tier_score":{"type":"score","score":1.5},"file_0":{"type":"score","score":1.0}}}).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).as_bytes()).await.unwrap();
    });
    std::env::set_var("HARNESS_AUTO_TIER_UNIT_KEY", "fixture-tier-key");
    let f = Fixture::new();
    let sid = f.create();
    f.service.registry.decision.configure(DecisionConfig {
        endpoint,
        api_key_env: "HARNESS_AUTO_TIER_UNIT_KEY".into(),
        auto_tier: true,
        prefetch_backend: "gemini".into(),
        timeout_ms: 3000,
        ..Default::default()
    });
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let model = ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid,
        workspace_root: f._dir.path().to_owned(),
        timings: Default::default(),
        tool_runner: None,
    };
    let prompt = PrefetchPrompt {
        target: router.active().clone(),
        ledger_and_notes: String::new(),
        hot_files: vec![HotFile { path: "source.rs".into(), current_blob_hash: "a".repeat(64) }],
        recent_text_turns: vec!["DO_NOT_DUPLICATE_PREVIOUS_ASSISTANT".into()],
        recent_tool_outputs: vec![],
        user_text: "hello".into(),
    };
    model.timings.lock().unwrap().auto_mode = Some(harness_types::auto_tier::AutoTierMode::Tier);
    let result = model.request_merged(&prompt).await;
    server.await.unwrap();
    let DecisionResult::Available(ref decision) = result else {
        panic!("available");
    };
    assert_eq!(decision.direction.as_deref(), Some("up"));
    assert_eq!(decision.confidence, Some(0.9));
    assert!(
        decision.tier_score.is_none() || decision.tier_score.is_some_and(|s| (s - 0.75).abs() < 1e-6),
        "{:?}",
        decision.tier_score
    );
    model.timings.lock().unwrap().turn_decision = Some(result);
    assert!(matches!(model.decision_or_low(prompt).await, Ok(PrefetchDecision::Pass)));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn rule_a_explicit_file_path_skips_decision_api_and_locates_locally() {
    use super::decision_settings_tests::{config, mock};
    for prefetch_next in [false, true] {
        let f = Fixture::new();
        let sid = f.create();
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let body = (1..=60)
            .map(|i| {
                if i == 42 {
                    r#"pub fn target_entry() { panic!("boom"); }"#.to_owned()
                } else {
                    format!("// line {i}")
                }
            })
            .collect::<Vec<_>>()
            .join(
                "
",
            );
        std::fs::write(root.join("src/worker.rs"), body).unwrap();
        let (url, hits, _seen, task) = mock(200, 0, 0.95).await;
        let mut cfg = config(url);
        cfg.prefetch_next = prefetch_next;
        f.service.registry.configure_decision(cfg);

        let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
        let timings = Arc::new(Mutex::new(PrefetchStageTimings { input_id: "rule-a".into(), ..Default::default() }));
        let model = Arc::new(ProviderPrefetchModel {
            registry: f.service.registry.clone(),
            session_id: sid.clone(),
            workspace_root: root,
            timings: Arc::clone(&timings),
            tool_runner: None,
        });
        let mut out = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents))
            .run(
                &HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() },
                &router,
                PrefetchInput {
                    input_id: InputId::new("rule-a"),
                    skip_prefetch: false,
                    workspace_root: f.service.resolve_workspace_path("isolated").unwrap(),
                    ledger_and_notes: String::new(),
                    hot_files: vec![],
                    recent_text_turns: vec![],
                    recent_tool_outputs: vec![],
                    user_text: "请看 src/worker.rs:40-44 为什么报错".into(),
                    screenshots: vec![],
                    main_supports_vision: false,
                },
            )
            .await;
        prefetch_next::annotate_completion(&timings, &mut out.event);
        commit_persistent_event(&f.service.dispatcher, &sid, None, &out.event).unwrap();

        assert_eq!(hits.load(Ordering::SeqCst), 0, "rule (a) must not call decision API");
        assert!(f.events(&sid, "decision.completed").is_empty());
        assert_eq!(out.action, harness_types::events::PrefetchAction::Prefetch);
        assert!(out.harness_notes[0].1.contains("target_entry"));
        let completed = &f.events(&sid, "prefetch.completed")[0];
        assert_eq!(completed["reason_code"], "precise_local");
        assert_eq!(completed["reason_label"], "本地精确定位完成");
        task.abort();
        let _ = task.await;
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn rule_b_empty_candidates_skips_decision_api_and_records_reason_code() {
    use super::decision_settings_tests::{config, mock};
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let (url, hits, _seen, task) = mock(200, 0, 0.95).await;
    let mut cfg = config(url);
    cfg.prefetch_next = true;
    f.service.registry.configure_decision(cfg);

    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let timings = Arc::new(Mutex::new(PrefetchStageTimings { input_id: "rule-b".into(), ..Default::default() }));
    let model = Arc::new(ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid.clone(),
        workspace_root: root.clone(),
        timings: Arc::clone(&timings),
        tool_runner: None,
    });
    let mut out = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents))
        .run(
            &HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() },
            &router,
            PrefetchInput {
                input_id: InputId::new("rule-b"),
                skip_prefetch: false,
                workspace_root: root,
                ledger_and_notes: String::new(),
                hot_files: vec![],
                recent_text_turns: vec![],
                recent_tool_outputs: vec![],
                user_text: "解释一下为什么这样设计".into(),
                screenshots: vec![],
                main_supports_vision: false,
            },
        )
        .await;
    prefetch_next::annotate_completion(&timings, &mut out.event);
    commit_persistent_event(&f.service.dispatcher, &sid, None, &out.event).unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 0, "rule (b) must not call decision API");
    assert!(f.events(&sid, "decision.completed").is_empty());
    assert_eq!(out.action, harness_types::events::PrefetchAction::Skipped);
    let completed = &f.events(&sid, "prefetch.completed")[0];
    assert_eq!(completed["reason_code"], "no_source_workset");
    assert_eq!(completed["reason_label"], "没有可定位的源码文件");
    task.abort();
    let _ = task.await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn net_negative_outcomes_auto_disable_decision_api_and_can_reenable() {
    use super::decision_settings_tests::{config, mock};
    let now_ms = auth::now_ms();
    let clock = Arc::new(harness_types::ManualClock::new(now_ms));
    let f = Fixture::with_clock(clock.clone());
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(
        root.join("source.rs"),
        "pub fn helper() {}
",
    )
    .unwrap();
    let cfg_path = f._dir.path().join("config.json");
    std::fs::write(&cfg_path, r#"{"schema_version":20}"#).unwrap();
    f.service.registry.configure_catalog(cfg_path.clone(), vec![]);

    let (url, hits, _seen, task) = mock(200, 0, 0.1).await;
    let mut cfg = config(url);
    cfg.prefetch_next = true;
    cfg.prefetch_auto_off_window = 3;
    f.service.registry.configure_decision(cfg);

    // Older positive outcome outside the 3-turn window must not prevent auto-off.
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "prefetch.outcome",
        None,
        json!({"schema_version": 2, "counts": {"covered": 50, "redundant": 0, "miss": 0}}),
        None,
        auth::now_ms(),
    );
    // Latest 3 outcomes have covered=1, redundant=2, miss=2 => net = -3 < 0.
    for (cov, red, mis) in [(1, 0, 1), (0, 1, 1), (0, 1, 0)] {
        append_observed_event(
            &f.service.dispatcher,
            &sid,
            "prefetch.outcome",
            None,
            json!({"schema_version": 2, "counts": {"covered": cov, "redundant": red, "miss": mis}}),
            None,
            auth::now_ms(),
        );
    }

    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let run_turn = |inp: &str| {
        let timings = Arc::new(Mutex::new(PrefetchStageTimings { input_id: inp.into(), ..Default::default() }));
        let model = Arc::new(ProviderPrefetchModel {
            registry: f.service.registry.clone(),
            session_id: sid.clone(),
            workspace_root: root.clone(),
            timings: Arc::clone(&timings),
            tool_runner: None,
        });
        let r = router.clone();
        let d = f.service.dispatcher.clone();
        let s = sid.clone();
        let wr = root.clone();
        let inp_owned = inp.to_owned();
        async move {
            let mut out = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents))
                .run(
                    &HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() },
                    &r,
                    PrefetchInput {
                        input_id: InputId::new(&inp_owned),
                        skip_prefetch: false,
                        workspace_root: wr,
                        ledger_and_notes: String::new(),
                        hot_files: vec![HotFile { path: "source.rs".into(), current_blob_hash: "a".repeat(64) }],
                        recent_text_turns: vec![],
                        recent_tool_outputs: vec![],
                        user_text: "trace helper behavior".into(),
                        screenshots: vec![],
                        main_supports_vision: false,
                    },
                )
                .await;
            prefetch_next::annotate_completion(&timings, &mut out.event);
            commit_persistent_event(&d, &s, None, &out.event).unwrap();
            out
        }
    };

    clock.advance_ms(250);
    let out1 = run_turn("auto-off-1").await;
    assert_eq!(hits.load(Ordering::SeqCst), 0, "auto-off must block decision API call");
    assert_eq!(out1.action, harness_types::events::PrefetchAction::Skipped);
    let state = f.service.registry.decision_get();
    assert_eq!(state["prefetch_backend"], "low");
    assert_eq!(state["prefetch_auto_off"]["active"], true);
    assert_eq!(state["prefetch_auto_off"]["net"], -3);
    assert_eq!(state["prefetch_auto_off"]["samples"], 3);
    assert_eq!(state["prefetch_auto_off"]["at_ms"], now_ms + 250);
    let ao_events = f.events(&sid, "prefetch.auto_off");
    assert_eq!(ao_events.len(), 1);
    assert_eq!(ao_events[0]["reason_code"], "net_negative_auto_off");
    assert_eq!(ao_events[0]["net"], -3);
    let completed = &f.events(&sid, "prefetch.completed")[0];
    assert_eq!(completed["reason_code"], "net_negative_auto_off");
    assert_eq!(completed["reason_label"], "净收益为负，已自动关闭决策 API");

    // With the default switches, off means off: the low tier must not be asked on every later turn instead.
    let mut default_switches = f.service.registry.decision.stored_config();
    default_switches.prefetch_next = false;
    f.service.registry.decision.configure(default_switches);
    let skipped = run_turn("auto-off-default").await;
    assert_eq!(skipped.action, harness_types::events::PrefetchAction::Skipped);
    assert_eq!(f.events(&sid, "prefetch.completed")[1]["reason_code"], "net_negative_auto_off");
    // The settings page sends the whole form on every save; that alone is not turning it back on.
    let saved = f
        .service
        .registry
        .decision_set(&f.admin, json!({"config": {"prefetch_backend": "low", "max_files": 4}}))
        .unwrap();
    assert_eq!(saved["prefetch_auto_off"]["active"], true);

    // Manual re-enable clears auto-off and advances watermark past old negative events.
    let reenabled =
        f.service.registry.decision_set(&f.admin, json!({"config": {"prefetch_backend": "gemini"}})).unwrap();
    assert_eq!(reenabled["prefetch_backend"], "gemini");
    assert!(reenabled["prefetch_auto_off"].is_null());

    let out2 = run_turn("auto-off-2").await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "re-enabled backend must call decision API again");
    assert_eq!(out2.action, harness_types::events::PrefetchAction::Pass);

    task.abort();
    let _ = task.await;
}
