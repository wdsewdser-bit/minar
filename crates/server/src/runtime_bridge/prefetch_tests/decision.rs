//! Whether a turn gets a lookup, and who decides it: rules, the decision API, or the low tier.

use super::*;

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
    use super::decision_settings_tests::{config, mock, GROWING_LIMITS, NEVER};
    let patient = Duration::from_secs(60);
    let cases = ["missing", "invalid", "exhausted", "positive", "pass"].map(|mode| (mode, patient));
    let mut timed_out = false;
    for (mode, limit) in cases.into_iter().chain(GROWING_LIMITS.map(|limit| ("timeout", limit))) {
        if timed_out {
            break;
        }
        let f = Fixture::new();
        f.service.registry.decision.set_request_limit(limit);
        let sid = f.create();
        let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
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
            if mode == "timeout" { NEVER } else { 0 },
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
        if mode == "timeout" && hits.load(Ordering::SeqCst) == 0 {
            continue; // The time was up before the request arrived: again with more.
        }
        timed_out = mode == "timeout";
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
    assert!(timed_out, "no request arrived before its time was up");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cli_classifier_that_does_not_answer_is_given_up_and_the_turn_can_continue() {
    let f = Fixture::new();
    let sid = f.create();
    let script = f._dir.path().join("silent-classifier.mjs");
    let marker = f._dir.path().join("classifier-started");
    std::fs::write(&script, format!(r#"
import readline from 'node:readline';import fs from 'node:fs';
const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({{input:process.stdin}}).on('line',line=>{{
 const r=JSON.parse(line);
 if(r.op==='initialize'){{emit({{type:'response',id:r.id,ok:true,result:{{state:'Idle',selfcheck:{{sdk:{{available:true,resume_session_at_supported:true}},cli:{{available:false}},preferred_transport:'sdk',warnings:[]}}}}}});return;}}
 emit({{type:'response',id:r.id,ok:true,result:{{accepted:true}}}});
 if(r.op==='send_turn')fs.writeFileSync({},'called');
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
    let clock = Arc::new(harness_types::ManualClock::new(0));
    let prefetcher = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents)).with_clock(clock.clone());
    let input = PrefetchInput {
        input_id: InputId::new("silent"),
        skip_prefetch: false,
        workspace_root: f._dir.path().to_owned(),
        ledger_and_notes: String::new(),
        hot_files: vec![HotFile { path: "source.rs".into(), current_blob_hash: "a".repeat(64) }],
        recent_text_turns: vec![],
        recent_tool_outputs: vec![],
        user_text: "inspect source.rs".into(),
    };
    let run = tokio::spawn(async move {
        let features = HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() };
        prefetcher.run(&features, &router, input).await
    });
    let asked = async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), asked).await.expect("the real CLI transport gets the request");
    clock.advance_ms(harness_runtime::prefetch::HARD_TIMEOUT.as_millis() as i64);
    let out = run.await.unwrap();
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
        Duration::from_secs(60),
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
    let DecisionResult::Available(ref decision) = result else {
        panic!("{result:?}");
    };
    server.await.unwrap();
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
        assert_eq!(completed["reason_label"], "Located in the local files");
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
    assert_eq!(completed["reason_label"], "There are no source files to look at");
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
    observe_event(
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
        observe_event(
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
    assert_eq!(completed["reason_label"], "It cost more than it saved, so the decision API was switched off");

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
