use super::w11_review_tests::{command, Fixture};
use super::*;
use harness_providers::{ClaudeBridge, ClaudeBridgeConfig};
use harness_types::{TokenUsage, WireRequest};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "subagent_background_tests.rs"]
mod background;
#[path = "subagent_claude_catalog_tests.rs"]
mod claude_catalog;
#[path = "ultra_api_tests.rs"]
mod ultra_api;

enum ScriptAction {
    Events(Vec<ModelEvent>),
    Error(ProviderError),
    Wait(Arc<tokio::sync::Notify>, Vec<ModelEvent>),
    Hang { cancelled: Arc<AtomicBool>, started: Option<Arc<AtomicBool>> },
}

#[derive(Default)]
struct RecordingSubagentProvider {
    requests: Mutex<Vec<PreparedRequest>>,
    probe_starts: Mutex<Vec<String>>,
    low_scripts: Mutex<VecDeque<ScriptAction>>,
    med_scripts: Mutex<VecDeque<ScriptAction>>,
    high_scripts: Mutex<VecDeque<ScriptAction>>,
    last_main_prefix: Mutex<Option<(String, Vec<String>, Value)>>,
    main_cache_reads: Mutex<Vec<(String, String, u64)>>,
}

impl RecordingSubagentProvider {
    fn push_low(&self, events: Vec<ModelEvent>) {
        self.low_scripts.lock().unwrap().push_back(ScriptAction::Events(events));
    }
    fn push_med(&self, events: Vec<ModelEvent>) {
        self.med_scripts.lock().unwrap().push_back(ScriptAction::Events(events));
    }
    fn push_med_error(&self, err: ProviderError) {
        self.med_scripts.lock().unwrap().push_back(ScriptAction::Error(err));
    }
    fn push_med_hang(&self, cancelled_flag: Arc<AtomicBool>) {
        self.med_scripts.lock().unwrap().push_back(ScriptAction::Hang { cancelled: cancelled_flag, started: None });
    }
    fn push_high(&self, events: Vec<ModelEvent>) {
        self.high_scripts.lock().unwrap().push_back(ScriptAction::Events(events));
    }
    fn take_requests(&self) -> Vec<PreparedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl RequestProvider for RecordingSubagentProvider {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::native_api(200_000)
    }

    fn prepare(&self, request: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
        let is_subagent = request.run_id.as_str().contains("subagent");
        let cache_read = if !is_subagent {
            let mut prev = self.last_main_prefix.lock().unwrap();
            let cur = (request.model_id.clone(), request.system_layers.clone(), request.tools_schema.clone());
            let hit = prev.as_ref().is_some_and(|p| *p == cur);
            if prev.is_none() || !hit {
                *prev = Some(cur);
            }
            let cr = if hit { 1200 } else { 0 };
            self.main_cache_reads.lock().unwrap().push((
                request.run_id.as_str().to_owned(),
                request.model_id.clone(),
                cr,
            ));
            cr
        } else {
            0
        };
        self.requests.lock().unwrap().push(request.clone());
        Ok(WireRequest {
            request_key: format!("{}:{}:{}", tier_to_str(request.tier), request.run_id.as_str(), cache_read),
            provider_id: request.provider_id,
            model_id: request.model_id,
            wire_hash: cache_read.to_string(),
            payload: json!({"tier": request.tier, "cache_read": cache_read, "fixture_sid":request.session_id}),
        })
    }

    fn start(
        &self,
        wire: WireRequest,
        cancel: CancellationToken,
    ) -> harness_providers::BoxFuture<std::result::Result<harness_providers::ModelStream, ProviderError>> {
        if let (Some(_), Some(sid)) = (wire.payload.get("max_tokens"), wire.payload["fixture_sid"].as_str()) {
            self.probe_starts.lock().unwrap().push(sid.to_owned());
        }
        let tier = wire.request_key.split(':').next().unwrap_or("low");
        let cache_read: u64 = wire.wire_hash.parse().unwrap_or(0);
        let action = match tier {
            "med" => self.med_scripts.lock().unwrap().pop_front(),
            "high" => self.high_scripts.lock().unwrap().pop_front(),
            _ => self.low_scripts.lock().unwrap().pop_front(),
        }
        .unwrap_or_else(|| ScriptAction::Events(vec![ModelEvent::TextDelta { text: "default-ok".into() }]));

        Box::pin(async move {
            let action = match action {
                ScriptAction::Wait(release, events) => tokio::select! {
                    _ = release.notified() => ScriptAction::Events(events),
                    _ = cancel.cancelled() => ScriptAction::Events(Vec::new()),
                },
                other => other,
            };
            match action {
                ScriptAction::Wait(..) => unreachable!(),
                ScriptAction::Error(err) => Err(err),
                ScriptAction::Hang { cancelled: flag, started } => {
                    struct CancelFlagGuard(CancellationToken, Arc<AtomicBool>);
                    impl Drop for CancelFlagGuard {
                        fn drop(&mut self) {
                            if self.0.is_cancelled() {
                                self.1.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                    let guard = CancelFlagGuard(cancel.clone(), flag.clone());
                    if let Some(started) = started {
                        started.store(true, Ordering::SeqCst);
                    }
                    let s = futures_util::stream::unfold(Some((cancel, flag, guard)), |state| async move {
                        let (c, f, _g) = state?;
                        c.cancelled().await;
                        f.store(true, Ordering::SeqCst);
                        None::<(
                            std::result::Result<ModelEvent, ProviderError>,
                            Option<(CancellationToken, Arc<AtomicBool>, CancelFlagGuard)>,
                        )>
                    });
                    Ok(Box::pin(s) as harness_providers::ModelStream)
                }
                ScriptAction::Events(mut events) => {
                    events.push(ModelEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: 1500,
                            output_tokens: 40,
                            cache_read_tokens: cache_read,
                            cache_write_tokens: if cache_read == 0 { 1200 } else { 0 },
                            reasoning_tokens: None,
                            cache_write_known: true,
                            cache_write_5m_tokens: None,
                            cache_write_1h_tokens: None,
                            cache_write_30m_tokens: None,
                            cache_write_12h_tokens: None,
                            quota_bucket_id: None,
                        },
                    });
                    events.push(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None });
                    let s = futures_util::stream::iter(events.into_iter().map(Ok));
                    Ok(Box::pin(s) as harness_providers::ModelStream)
                }
            }
        })
    }
}

async fn setup_tiered_fixture(policy_id: &str) -> (Fixture, Arc<RecordingSubagentProvider>, String) {
    setup_tiered_fixture_on(Fixture::new(), policy_id).await
}

async fn setup_tiered_fixture_on(f: Fixture, policy_id: &str) -> (Fixture, Arc<RecordingSubagentProvider>, String) {
    let provider = Arc::new(RecordingSubagentProvider::default());
    f.service.registry.register(ProviderEntry {
        id: "tiered".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["model-low".into(), "model-med".into(), "model-high".into()],
        has_key: true,
        provider: Some(provider.clone()),
    });
    for (tier_s, model, thinking) in [
        ("low", "model-low", ThinkingLevel::Off),
        ("med", "model-med", ThinkingLevel::Medium),
        ("high", "model-high", ThinkingLevel::High),
        ("xhigh", "model-high", ThinkingLevel::XHigh),
    ] {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("tier-set-{tier_s}"),
                    json!({
                        "scope": "machine",
                        "tier": tier_s,
                        "primary": {
                            "provider_id": "tiered",
                            "model_id": model,
                            "default_thinking": thinking,
                        }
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
                "create-tiered",
                json!({
                    "workspace_id": "isolated",
                    "baseline_tier": "low",
                    "policy_id": policy_id,
                    "features_override": {
                        "enable_anti_slump": true,
                        "anti_slump_mode": "subagent",
                        "enable_rationale": false,
                        "enable_prefetch": false,
                        "tool_surface_mode": "classic_tools"
                    }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    (f, provider, sid)
}

fn tool_call_events(id: &str, name: &str, input: Value) -> Vec<ModelEvent> {
    vec![
        ModelEvent::ToolCall { call_id: CallId::new(id), name: name.into(), input },
        ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
    ]
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn anti_slump_subagent_success_preserves_main_cache_read_and_uses_med_model() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::write(
        ws.join("target.txt"),
        "anchor line 1
anchor line 2
",
    )
    .unwrap();

    // Seed file_workset for this session so workset anchors appear in TaskBrief.
    f.service.store.write_with({
        let sid = sid.clone();
        move |tx, _| {
            tx.execute(
                "INSERT INTO file_workset (workspace_id, session_id, path_key, path_display, current_blob_hash, rev_short, last_touched_seq, is_hot, is_pinned, updated_at_ms) VALUES ('isolated', ?1, 'target.txt', 'target.txt', '0000000000000000', '00000000', 1, 1, 0, 1000)",
                [&sid],
            )?;
            Ok(())
        }
    }).unwrap();

    // Turn 1: two consecutive bash failures on low tier -> triggers med subagent -> main continues on low.
    provider.push_low(tool_call_events(
        "b1",
        "bash",
        json!({"cmd": "node -e \"console.error('FIRST_FAIL'); process.exit(7)\""}),
    ));
    provider.push_low(tool_call_events(
        "b2",
        "bash",
        json!({"cmd": "node -e \"console.error('SECOND_FAIL'); process.exit(9)\""}),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "main-recovered-turn1".into() }]);

    // Med subagent reads target.txt then returns advice.
    provider.push_med(tool_call_events("sub-r1", "read", json!({"path": "target.txt"})));
    provider.push_med(vec![ModelEvent::TextDelta { text: "SUBAGENT_DIAGNOSIS: fix exit code".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "t1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "ORIGINAL_USER_REQUEST_FIX_BUILD"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;

    // Turn 2: same main session continues on low; a single failure must NOT re-trigger subagent.
    provider.push_low(tool_call_events("b3", "bash", json!({"cmd": "node -e \"process.exit(5)\""})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "main-turn2-done".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "t2",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "continue work"}]}),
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

    let reqs = provider.take_requests();
    let main_reqs: Vec<_> = reqs.iter().filter(|r| !r.run_id.as_str().contains("subagent")).collect();
    let sub_reqs: Vec<_> = reqs.iter().filter(|r| r.run_id.as_str().contains("subagent")).collect();

    // Main session never changed model or prefix.
    assert!(main_reqs.iter().all(|r| r.tier == Tier::Low && r.model_id == "model-low"));
    let sys0 = &main_reqs[0].system_layers;
    let tools0 = &main_reqs[0].tools_schema;
    assert!(main_reqs.iter().all(|r| &r.system_layers == sys0 && &r.tools_schema == tools0));

    // Verify cache_read > 0 across main steps and turns (no model/prefix switch, no cache downgrade).
    let cache_reads = provider.main_cache_reads.lock().unwrap().clone();
    assert_eq!(cache_reads.len(), 5, "expected 3 steps in turn 1 + 2 steps in turn 2: {cache_reads:?}");
    assert_eq!(cache_reads[0].2, 0); // cold start step 0
    assert!(
        cache_reads.iter().skip(1).all(|(_, m, cr)| m == "model-low" && *cr > 0),
        "all subsequent main steps/turns must keep cache_read > 0: {cache_reads:?}"
    );
    assert!(f.events(&sid, "provider.warning").iter().all(|w| w["code"] != "CACHE_DOWNGRADE"));

    // Subagent ran once using med tier (model-med) with full Harness-built TaskBrief.
    assert_eq!(sub_reqs.len(), 2);
    assert!(sub_reqs.iter().all(|r| r.tier == Tier::Med && r.model_id == "model-med"));
    let brief_text = serde_json::to_string(&sub_reqs[0].messages).unwrap();
    assert!(brief_text.contains("ORIGINAL_USER_REQUEST_FIX_BUILD"));
    assert!(brief_text.contains("FIRST_FAIL"));
    assert!(brief_text.contains("SECOND_FAIL"));
    assert!(brief_text.contains("target.txt"));
    assert!(brief_text.contains("anchor line 1"));
    assert!(brief_text.contains("前面失败的做法不要重试"));

    // Main step 3 received subagent conclusion via HarnessNote at the tail, NOT inside ToolResult.
    let tool_results_text: String = main_reqs[2]
        .messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            Block::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!tool_results_text.contains("SUBAGENT_DIAGNOSIS"), "subagent conclusion must not be mixed into ToolResult");
    assert!(!tool_results_text.contains("ANTI-SLUMP"), "legacy anti-slump tag must not appear in ToolResult");

    let tail_msg = main_reqs[2].messages.last().expect("tail message");
    // With automatic windows enabled, evidence receipts coexist with the actionable final note.
    assert!(tail_msg.blocks.iter().any(|b| matches!(b,
        Block::HarnessNote { source, text } if source == "history" && text.contains("[#"))));
    assert!(matches!(tail_msg.blocks.last(), Some(Block::HarnessNote { source, text })
        if source == "harness_runtime" && text.contains("SUBAGENT_DIAGNOSIS: fix exit code")));
    assert_eq!(tail_msg.source, Provenance::CoreSynthetic);
    assert!(matches!(main_reqs[2].messages.get(main_reqs[2].messages.len() - 2).map(|m| m.role), Some(Role::Tool)));
    let note_text = tail_msg
        .blocks
        .iter()
        .find_map(|b| match b {
            Block::HarnessNote { source, text } if source == "harness_runtime" => Some(text.as_str()),
            _ => None,
        })
        .expect("tail message must contain Block::HarnessNote from harness_runtime");
    assert!(note_text.contains("Harness 运行时"), "must attribute to Harness runtime: {note_text}");
    assert!(note_text.contains("SUBAGENT_DIAGNOSIS: fix exit code"));
    for forbidden in ["思考", "reasoning", "推理", "ANTI-SLUMP SUBAGENT"] {
        assert!(
            !note_text.to_lowercase().contains(&forbidden.to_lowercase()),
            "forbidden wording {forbidden} in {note_text}"
        );
    }
    // Earlier cached prefix messages remain untouched.
    let prefix_len = main_reqs[1].messages.len();
    assert_eq!(&main_reqs[2].messages[..prefix_len], &main_reqs[1].messages[..]);

    // Events persisted in SQLite.
    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["tier"], "med");
    assert_eq!(started[0]["model"], "model-med");
    assert_eq!(started[0]["automatic"], true);
    assert!(started[0]["trigger_reason"].as_str().unwrap_or("").contains("BASH_NON_ZERO_EXIT"));

    let completed = f.events(&sid, "subagent.completed");
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0]["tier"], "med");
    assert_eq!(completed[0]["model"], "model-med");
    assert_eq!(completed[0]["automatic"], true);
    assert!(completed[0]["duration_ms"].as_u64().is_some());
    assert!(completed[0]["summary"].as_str().unwrap_or("").contains("SUBAGENT_DIAGNOSIS: fix exit code"));
    assert!(completed[0]["usage"]["input_tokens"].as_u64().is_some());
    f.service
        .store
        .read_with(|c| {
            let (count, model, input) = c.query_row(
                "SELECT count(*),model_id,sum(input_uncached) FROM usage WHERE purpose='subagent'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, u64>(2)?)),
            )?;
            assert_eq!(count, 1);
            assert_eq!(model, "model-med");
            assert_eq!(input, completed[0]["usage"]["input_tokens"].as_u64().unwrap());
            Ok(())
        })
        .unwrap();
    assert!(completed[0]["trigger_reason"].as_str().unwrap_or("").contains("BASH_NON_ZERO_EXIT"));

    let tool_states: Vec<_> = f.events(&sid, "tool.state").into_iter().filter(|e| e["name"] == "subagent").collect();
    assert!(tool_states
        .iter()
        .any(|e| e["state"] == "completed" && e["model"] == "model-med" && e["summary"].is_string()));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn anti_slump_subagent_failure_persists_reason_and_main_continues() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(tool_call_events("f1", "bash", json!({"cmd": "node -e \"process.exit(2)\""})));
    provider.push_low(tool_call_events("f2", "bash", json!({"cmd": "node -e \"process.exit(3)\""})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "main-continued-after-refusal".into() }]);
    provider.push_med_error(ProviderError::Protocol {
        message: "Sonnet 5.5 safeguards flagged / Details: [reasoning_extraction]".into(),
    });

    f.service
        .turn_send(
            &f.admin,
            command(
                "t-fail",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "fix build"}]}),
            ),
        )
        .await
        .unwrap();
    let fin = f.finalized(&sid).await;
    assert_eq!(fin["text"], "main-continued-after-refusal");

    let run_fin = f.events(&sid, "run.finished");
    assert_eq!(run_fin[0]["status"], "succeeded");
    let failed = f.events(&sid, "subagent.failed");
    assert_eq!(failed.len(), 1);
    assert!(failed[0]["duration_ms"].as_u64().is_some());
    assert!(failed[0]["error"].as_str().unwrap().contains("reasoning_extraction"));
    assert!(failed[0]["summary"].is_null());

    let sub_states: Vec<_> = f
        .events(&sid, "tool.state")
        .into_iter()
        .filter(|e| e["name"] == "subagent" && e["state"] == "failed")
        .collect();
    assert_eq!(sub_states.len(), 1);
    assert!(sub_states[0]["error"].as_str().unwrap().contains("reasoning_extraction"));
    assert!(sub_states[0]["output"].as_str().unwrap().contains("子代理失败，主会话保持原模型继续"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn anti_slump_subagent_timeout_persists_reason_and_main_continues() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    f.service
        .turn_send(
            &f.admin,
            command(
                "seed-t",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "warm"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    // Use a short deadline on a dedicated runner. Admission and startup count
    // toward it, so the provider need not have started for the timeout to be valid.
    let runner_cancel = CancellationToken::new();
    let runner_arc = {
        let mut runner = SessionToolRunner::new(
            sid.clone(),
            "isolated".into(),
            f._dir.path().join("data/workspaces/isolated"),
            f.service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures {
                enable_anti_slump: true,
                anti_slump_mode: harness_types::features::AntiSlumpMode::Subagent,
                enable_rationale: false,
                ..Default::default()
            })),
            Arc::new(Mutex::new("auto_approve".into())),
            f.service.dispatcher.clone(),
            Arc::clone(&f.service.permissions),
        );
        runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
        *runner.subagent_timeout_override_ms.lock().unwrap() = Some(150);
        runner.on_turn_context("auto timeout test".into(), Tier::Low);
        runner
    };
    provider.push_med_hang(Arc::new(AtomicBool::new(false)));
    let r1 = runner_arc
        .execute(
            CallId::new("auto-to-1"),
            "bash".into(),
            json!({"cmd": "node -e \"process.exit(4)\""}),
            runner_cancel.clone(),
        )
        .await;
    assert!(r1.is_error);
    let r2 = runner_arc
        .execute(CallId::new("auto-to-2"), "bash".into(), json!({"cmd": "node -e \"process.exit(5)\""}), runner_cancel)
        .await;
    assert!(r2.is_error);
    assert!(!r2.output.contains("ANTI-SLUMP SUBAGENT"), "{}", r2.output);
    assert!(!r2.output.contains("deadline exceeded"), "{}", r2.output);
    assert_eq!(r2.harness_notes.len(), 1);
    assert_eq!(r2.harness_notes[0].0, "harness_runtime");
    assert!(r2.harness_notes[0].1.contains("Harness 运行时"), "{}", r2.harness_notes[0].1);
    assert!(r2.harness_notes[0].1.contains("deadline exceeded"), "{}", r2.harness_notes[0].1);
    let failed = f.events(&sid, "subagent.failed");
    assert_eq!(failed.len(), 1);
    assert!(failed[0]["error"].as_str().unwrap().contains("deadline exceeded"));
    let sub_states: Vec<_> = f
        .events(&sid, "tool.state")
        .into_iter()
        .filter(|e| e["name"] == "subagent" && e["state"] == "failed")
        .collect();
    assert_eq!(sub_states.len(), 1);
    assert!(sub_states[0]["error"].as_str().unwrap().contains("deadline exceeded"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_timeout_evidence_uses_the_projected_classic_read() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let marker = "subagent-read-unique-body";
    std::fs::write(root.join("timeout-evidence.txt"), format!("{marker}\n")).unwrap();

    provider.push_low(tool_call_events(
        "evidence-subagent", "subagent",
        json!({"background": false, "brief":"Inspect the fixture", "context":"fresh", "allow_write":false, "timeout_ms":2_000}),
    ));
    provider.push_med(tool_call_events("evidence-read", "read", json!({"path":"timeout-evidence.txt"})));
    let cancelled = Arc::new(AtomicBool::new(false));
    provider.push_med_hang(cancelled.clone());
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent continued".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "subagent-model-view",
                json!({
                    "session_id":sid, "skip_prefetch":true,
                    "content":[{"type":"text","text":"Inspect the fixture."}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "parent continued");
    assert!(cancelled.load(Ordering::SeqCst), "timeout must cancel the second child request");

    let requests = provider.take_requests();
    let sent = requests
        .iter()
        .filter(|r| r.run_id.as_str().contains("subagent"))
        .flat_map(|r| &r.messages)
        .flat_map(|m| &m.blocks)
        .find_map(|b| match b {
            Block::ToolResult { call_id, content, is_error: false, .. } if call_id.as_str() == "evidence-read" => {
                Some(content.as_str())
            }
            _ => None,
        })
        .expect("child provider must receive the read result before the timeout");
    let projected: Value = serde_json::from_str(sent).unwrap();
    assert!(projected.get("content").is_none());
    assert_eq!(projected["numbered_content"], format!("1: {marker}"));

    let event = f
        .events(&sid, "tool.state")
        .into_iter()
        .find(|e| e["call_id"] == "evidence-subagent" && e["state"] == "completed")
        .expect("the timed-out child must report partial findings");
    assert_eq!(event["timed_out"], true);
    assert_eq!(event["partial"], true);
    let output = event["output"].as_str().unwrap();
    let (_, evidence) = output.split_once("已收集只读工具证据：\n").unwrap();
    let (call, excerpt) = evidence.split_once('\n').unwrap();
    assert!(call.starts_with("[read("));
    assert_eq!(excerpt, sent, "the timeout excerpt must use the same projected text as the child request");
    assert_eq!(output.matches(marker).count(), 1, "no duplicate file body in the timeout excerpt");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_subagent_timeout_cancel_tier_and_parent_permissions() {
    let (f, provider, sid) = setup_tiered_fixture("ask").await;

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
        && e["error"].as_str().unwrap().contains("deadline exceeded")));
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
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(cancel_flag.load(Ordering::SeqCst), "cancelling parent turn must cancel child subagent");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_api_child_run_code_approval_lands_on_parent() {
    let (f, provider, sid) = setup_tiered_fixture("ask").await;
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

    // 第一次：h.write 的审批必须出现在父会话上；回“始终允许”记在父会话。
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

    // 第二次：父会话上的“始终允许”对新的前台 API 子代理生效，不再弹审批。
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
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("rc2.txt")).unwrap(), "two");
    assert_eq!(f.events(&sid, "permission.requested").len(), 1);
    assert_eq!(child_permission_requests(), 0);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_subagent_path_works_end_to_end() {
    exercise_claude_bridge_subagent(false, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_background_subagent_wakes_parent_via_mcp() {
    exercise_claude_bridge_subagent(true, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_ultra_team_admits_card_and_binds_evidence() {
    exercise_claude_bridge_subagent(true, true).await;
}

async fn exercise_claude_bridge_subagent(background: bool, team: bool) {
    let f = Fixture::new();
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("clue.txt"), "CLUE_42").unwrap();
    let script = f._dir.path().join("claude-subagent-mock.mjs");
    std::fs::write(
        &script,
        r#"
import readline from 'node:readline';
const emit = (x) => console.log(JSON.stringify(x));
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    emit({ type: 'response', id: r.id, ok: true, result: { state: 'Idle', selfcheck: { sdk: { available: true, resume_session_at_supported: true }, cli: { available: false }, preferred_transport: 'sdk', warnings: [] } } });
    return;
  }
  emit({ type: 'response', id: r.id, ok: true, result: { accepted: true } });
  if (r.op !== 'send_turn') return;
  const env = Object.values(p.mcp_servers)[0].env;
  const team = __TEAM__;
  if (p.model === 'claude-low') {
    if (team !== !!p.team_updates_endpoint) throw Error('wrong team delivery scope at root');
    const prompt = JSON.stringify(p.prompt ?? '');
    if (team && prompt.includes('<task-notification>')) {
      const auth = {'Content-Type':'application/json', 'X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN};
      const post = args => fetch(env.HARNESS_MCP_ENDPOINT, {method:'POST', headers:auth,
        body:JSON.stringify({tool:'team',arguments:args})}).then(r=>r.json());
      const board = await post({action:'read'});
      if (!board.ok) throw Error(board.output);
      const card = JSON.parse(board.output).cards[0];
      if (card.card_state !== 'ready_to_verify' || card.job_state !== 'succeeded' || card.artifacts.length !== 1)
        throw Error('finished card was not ready for judgment: '+JSON.stringify(card));
      const decision = await post({action:'decide',question:card.open_questions[0].id,text:'Use the stable fixture'});
      if (!decision.ok) throw Error(decision.output);
      const artifact = await post({action:'read',card:card.label,evidence:card.artifacts[0]});
      if (!artifact.ok || !artifact.output.includes('CLUE_42')) throw Error('owner cannot inspect the cited artifact');
      const accepted = await post({action:'accept',card:card.label,evidence:card.artifacts[0]});
      if (!accepted.ok || !JSON.parse(accepted.output).accepted) throw Error('judgment was not accepted: '+accepted.output);
    }
    const out = prompt.includes('<task-notification>') ? { ok: true, output: 'NOTIFIED:' + prompt } : await (await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'cb-sub-1', tool: 'subagent', arguments: { ...(__BACKGROUND__ ? {} : {background: false}), brief: 'inspect clue.txt', context: 'fresh', allow_write: false, ...(team ? {tier:'med', team_card:{}} : {}) } }),
    })).json();
    const reply = out.ok ? 'PARENT_GOT:' + out.output : 'PARENT_ERR:' + out.output;
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-parent', uuid: 'u1', message: { content: [{ type: 'text', text: reply }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-parent', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  } else {
    if (env.HARNESS_READONLY !== 'true' || env.HARNESS_DISABLE_SUBAGENT !== 'true') {
      throw new Error('child MCP env missing readonly/disable_subagent');
    }
    // Exercise actual stdio discovery, not only a forged direct HTTP tool call.
    const {spawnSync} = await import('node:child_process');
    const server = p.mcp_servers.harness;
    const discovery = spawnSync(server.command, server.args, {env:{...process.env,...env}, input:JSON.stringify({jsonrpc:'2.0',id:1,method:'tools/list'})+'\n',encoding:'utf8'});
    if(discovery.status !== 0) throw Error(discovery.stderr);
    const listed = JSON.parse(discovery.stdout.trim()).result?.tools;
    const names = ['glob','grep','read','report_blocker','report_safety_block','run_code','session_logs', ...(team ? ['team'] : [])];
    if (team !== !!p.team_updates_endpoint) throw Error('wrong team injection scope');
    if(JSON.stringify(listed?.map(t=>t.name).sort()) !== JSON.stringify(names)) throw Error('child tool table missing: '+discovery.stdout);
    const runTool = listed.find(t => t.name === 'run_code');
    if (!runTool.description.includes('h.session_logs') || runTool.description.includes('h.write') || runTool.inputSchema.properties.squash_transaction) {
      throw Error('invalid readonly run_code schema: '+JSON.stringify(runTool));
    }
    const runCode = async (code) => {
      const res = await fetch(env.HARNESS_MCP_ENDPOINT, {
        method: 'POST',
        headers: {'Content-Type':'application/json', 'X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN},
        body: JSON.stringify({tool:'run_code', arguments:{code}}),
      });
      if (res.status !== 200) throw Error('readonly run_code was not dispatched: '+await res.text());
      return res.json();
    };
    for (const code of ["await h.write('never.txt', 'forbidden');", "await h.bash('echo unexpected');", "await h.browser([{action:'snapshot'}]);"]) {
      const denied = await runCode(code);
      if (denied.ok || !denied.is_error || !denied.output.includes('PERMISSION_DENIED')) throw Error('helper not rejected: '+JSON.stringify(denied));
    }
    const readFromCode = await runCode("return (await h.read('clue.txt')).content;");
    if (!readFromCode.ok || JSON.parse(readFromCode.output).value !== 'CLUE_42') throw Error('readonly run_code read failed: '+JSON.stringify(readFromCode));
    const logsFromCode = await runCode("return (await h.session_logs({limit:1})).count;");
    if (!logsFromCode.ok || !Number.isInteger(JSON.parse(logsFromCode.output).value)) throw Error('readonly run_code logs failed: '+JSON.stringify(logsFromCode));
    const readRes = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'cb-child-r', tool: 'read', arguments: { path: 'clue.txt' } }),
    });
    const readJson = await readRes.json();
    if (team) {
      const auth = {'Content-Type':'application/json', 'X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN};
      const post = args => fetch(env.HARNESS_MCP_ENDPOINT, {method:'POST', headers:auth,
        body:JSON.stringify({tool:'team',arguments:args})}).then(r=>r.json());
      const evidence = readJson.content.find(b => b.text?.startsWith('Evidence handle: '))?.text.split(' ').at(-1);
      if (!evidence) throw Error('read did not publish a host handle');
      if ((await post({action:'post_fact',text:'not bound',evidence:'e999999'})).ok) throw Error('forged evidence accepted');
      const bound = await post({action:'post_fact',text:'fixture interface',evidence});
      if (!bound.ok) throw Error('fact did not bind to admitted card: '+bound.output);
      const question = await post({action:'ask',owner:'owner',text:'Which fixture should be used?'});
      if (!question.ok) throw Error('child could not ask owner: '+question.output);
      if ((await post({action:'accept',evidence})).ok) throw Error('child self-accepted');
      const empty = await fetch(p.team_updates_endpoint, {method:'POST',headers:auth,body:JSON.stringify({op:'offer'})}).then(r=>r.json());
      if (empty.through !== null) throw Error('publisher received its own unmatched fact');
    }
    const blockedWrite = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'cb-child-w', tool: 'write', arguments: { path: 'nope.txt', content: 'x' } }),
    });
    if (blockedWrite.status !== 400) throw new Error('readonly child write must be blocked at MCP boundary');
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-child', uuid: 'u2', message: { content: [{ type: 'text', text: 'CHILD_FOUND:' + readJson.output }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-child', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  }
});
"#.replace("__BACKGROUND__", if background { "true" } else { "false" })
   .replace("__TEAM__", if team { "true" } else { "false" }),
    )
    .unwrap();

    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    for (tier_s, model, thinking) in
        [("low", "claude-low", ThinkingLevel::Off), ("med", "claude-med", ThinkingLevel::Medium)]
    {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("cb-tier-{tier_s}"),
                    json!({
                        "scope": "machine",
                        "tier": tier_s,
                        "primary": {
                            "provider_id": "cb",
                            "model_id": model,
                            "default_thinking": thinking,
                        }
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
                "cb-create",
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

    if team {
        let team_sid = sid.clone();
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute(
                    "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                    [team_sid],
                )?;
                Ok(())
            })
            .unwrap();
    }
    f.service
        .turn_send(
            &f.admin,
            command("cb-turn", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "delegate via claude-bridge"}]})),
        )
        .await
        .unwrap();
    let fin = f.finalized(&sid).await;
    let text = fin["text"].as_str().unwrap();
    if background {
        assert!(text.contains("PARENT_GOT:子代理已在后台派发") && text.contains("[subagent_id:"), "{text}");
        assert!(!text.contains("CLUE_42"), "{text}");
        let report = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(e) = f
                    .events(&sid, "message.finalized")
                    .into_iter()
                    .find(|e| e["text"].as_str().is_some_and(|text| text.contains("PARENT_GOT:NOTIFIED:")))
                {
                    break e;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        let report = report["text"].as_str().unwrap();
        assert!(report.contains("CHILD_FOUND:") && report.contains("CLUE_42"));
        if team {
            assert!(report.contains("[Team: direct owner]") && report.contains("fixture interface"), "{report}");
        }
    } else {
        assert!(text.contains("PARENT_GOT:CHILD_FOUND:"), "{text}");
        assert!(text.contains("CLUE_42"), "{text}");
    }
    assert!(!ws.join("never.txt").exists());

    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["provider"], "cb");
    assert_eq!(started[0]["model"], "claude-med");
    if team {
        let child = started[0]["child_id"].as_str().unwrap();
        f.service
            .store
            .read_with(|db| {
                let run: String =
                    db.query_row("SELECT team FROM team_cards WHERE child=?1", [child], |row| row.get(0))?;
                let board = harness_store::team::read_root(db, &sid, &run)?;
                let raw = board.to_string();
                assert!(raw.contains("fixture interface") && raw.contains("direct_owner"), "{raw}");
                assert!(!raw.contains("not bound"), "{raw}");
                assert_eq!(board["cards"][0]["card_state"], "accepted");
                assert_eq!(board["cards"][0]["questions"][0]["decision"], "Use the stable fixture");
                Ok(())
            })
            .unwrap();
    }
    bridge.shutdown(Duration::from_secs(2)).await;
}

#[test]
fn harness_note_block_stays_out_of_tool_output_and_preserves_anthropic_and_chat_prefixes() {
    use harness_providers::{
        anthropic::{AnthropicConfig, AnthropicProvider},
        chat_completions::{ChatCompletionsConfig, ChatCompletionsDialect, ChatCompletionsProvider},
        RequestProvider,
    };
    let sys = vec!["static-layer-1".to_owned(), "static-layer-2".to_owned()];
    let tools_schema = json!({"mode": "classic_tools", "tools": [{"name": "bash", "description": "run", "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}}]});
    let mk_msg = |id: &str, seq: u64, role: Role, blocks: Vec<Block>| Message {
        id: harness_types::MessageId::new(id),
        seq,
        role,
        blocks,
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: seq < 3,
        native_items: vec![],
    };
    let base_msgs = vec![
        mk_msg("u1", 1, Role::User, vec![Block::Text { text: "turn 1".into() }]),
        mk_msg(
            "a1",
            2,
            Role::Assistant,
            vec![Block::ToolUse {
                call_id: CallId::new("c1"),
                name: "bash".into(),
                input: json!({"cmd": "exit 1"}),
                rationale: None,
            }],
        ),
        mk_msg(
            "t1",
            3,
            Role::Tool,
            vec![Block::ToolResult {
                call_id: CallId::new("c1"),
                content: "exit 1".into(),
                is_error: true,
                images: Vec::new(),
                artifact_ref: None,
            }],
        ),
    ];
    let mut with_note_msgs = base_msgs.clone();
    with_note_msgs.push(mk_msg(
        "n1",
        4,
        Role::User,
        vec![Block::HarnessNote {
            source: "harness_runtime".into(),
            text: "Harness 运行时诊断通告：改用 python3 测试。".into(),
        }],
    ));

    let mk_req = |msgs| PreparedRequest {
        session_id: SessionId::new("s1"),
        run_id: RunId::new("r1"),
        step_id: StepId::new("st1"),
        provider_id: ProviderId::new("p1"),
        model_id: "claude-sonnet-5-5".into(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: QuotaBucketId::new("q1"),
        system_layers: sys.clone(),
        messages: msgs,
        tools_schema: tools_schema.clone(),
        max_output_tokens: 1024,
    };

    let anth = AnthropicProvider::new(AnthropicConfig { api_key: Some("sk-test".into()), ..Default::default() });
    let w_base = anth.prepare(mk_req(base_msgs.clone())).unwrap();
    let w_note = anth.prepare(mk_req(with_note_msgs.clone())).unwrap();
    assert_eq!(w_base.payload["system"], w_note.payload["system"], "Anthropic system prefix must remain identical");
    assert_eq!(w_base.payload["tools"], w_note.payload["tools"], "Anthropic tools prefix must remain identical");
    assert_eq!(
        harness_providers::anthropic::count_cache_breakpoints(&w_base.payload),
        harness_providers::anthropic::count_cache_breakpoints(&w_note.payload)
    );
    let anth_last = w_note.payload["messages"].as_array().unwrap().last().unwrap();
    let anth_last_blocks = anth_last["content"].as_array().unwrap();
    assert_eq!(anth_last_blocks[0]["type"], "tool_result");
    assert_eq!(anth_last_blocks[0]["content"], "exit 1");
    assert_eq!(anth_last_blocks[1]["type"], "text");
    assert!(anth_last_blocks[1]["text"].as_str().unwrap().contains("<harness_note source=\"harness_runtime\">"));

    let chat = ChatCompletionsProvider::new(ChatCompletionsConfig {
        dialect: ChatCompletionsDialect::DeepSeek,
        base_url: "http://127.0.0.1:8788/v1".into(),
        api_key: Some("sk-test".into()),
        cache_ttl_secs: 300,
        strip_historical_thinking: false,
        stream_include_usage: true,
        default_quota_bucket_id: QuotaBucketId::new("q1"),
        retry_policy: Default::default(),
        http_timeouts: Default::default(),
        extra_body: Default::default(),
    });
    let mut r_chat = mk_req(with_note_msgs);
    r_chat.model_id = "deepseek-v4.1-flash".into();
    let w_chat = chat.prepare(r_chat).unwrap();
    let msgs = w_chat.payload["messages"].as_array().unwrap();
    let tool_msg = &msgs[msgs.len() - 2];
    let tail_msg = &msgs[msgs.len() - 1];
    assert_eq!(tool_msg["role"], "tool");
    assert_eq!(tool_msg["content"], "exit 1");
    assert_eq!(tail_msg["role"], "user");
    assert!(tail_msg["content"].as_str().unwrap().contains("<harness_note source=\"harness_runtime\">"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn anti_slump_brief_includes_files_named_by_failed_commands() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::write(ws.join("step_one.js"), "console.error('STEP_ONE_FAIL');process.exit(7);\n").unwrap();
    // 该文件从未被主会话读取，file_workset 里没有它；只能从失败命令里定位。
    // The file is never read by the main session, so only the failed command names it.
    provider.push_low(tool_call_events("f1", "bash", json!({"cmd": "node step_one.js"})));
    provider.push_low(tool_call_events("f2", "bash", json!({"cmd": "node step_two.js"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "main-after-note".into() }]);
    provider.push_med(vec![ModelEvent::TextDelta { text: "SUBAGENT_SAW_FILES".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command("t-files", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "run the two scripts"}]})),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let reqs = provider.take_requests();
    let sub: Vec<_> = reqs.iter().filter(|r| r.run_id.as_str().contains("subagent")).collect();
    assert_eq!(sub.len(), 1, "one subagent consultation expected");
    let brief = serde_json::to_string(&sub[0].messages).unwrap();
    assert!(brief.contains("Files referenced by the failed operations"), "{brief}");
    assert!(brief.contains("step_one.js"), "{brief}");
    assert!(brief.contains("STEP_ONE_FAIL"), "the referenced file excerpt must reach the subagent: {brief}");
}

fn tiered_bindings(low: &str, med: &str) -> Vec<TierBindingInfo> {
    [
        (Tier::Low, low, ThinkingLevel::Off),
        (Tier::Med, med, ThinkingLevel::Medium),
        (Tier::High, "model-high", ThinkingLevel::High),
        (Tier::XHigh, "model-high", ThinkingLevel::XHigh),
    ]
    .into_iter()
    .map(|(tier, model, th)| TierBindingInfo {
        tier,
        primary: TierBindingTarget {
            provider_id: ProviderId::new("tiered"),
            model_id: model.into(),
            default_thinking: th,
        },
        fallback: None,
    })
    .collect()
}

fn machine_model(f: &Fixture, tier: &str) -> String {
    let tier = tier.to_owned();
    f.service
        .store
        .read_with(move |c| {
            Ok(c.query_row(
                "SELECT primary_model_id FROM tier_binding WHERE scope='machine' AND owner_id='default' AND tier=?1",
                [tier],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

/// 回归（8787，6bb9ad0）：DB 首次播种后 config.json 把 med 改成别的模型，防滑坡子代理必须用 config 的 med，
/// 而不是 DB 里旧的（等于内置默认的）med；界面改过、config 没变的档位不被覆盖。
/// Regression: after the DB was seeded, a config.json med edit must drive the anti-slump subagent;
/// tiers changed via tier.set with an unchanged config are kept.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_follows_user_config_med_over_stale_db_binding() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    // DB 现状：med=model-med（等于内置默认）；low 被界面改成 model-ui-low。
    f.service
        .tier_set(&f.admin, command("ui-low", json!({"scope":"machine","tier":"low","primary":{"provider_id":"tiered","model_id":"model-ui-low","default_thinking":"off"}})))
        .await
        .unwrap();
    let builtin = tiered_bindings("model-low", "model-med");
    *f.service.default_bindings.lock().unwrap() = tiered_bindings("model-low", "model-user-med");
    assert_eq!(f.service.sync_config_tiers(&builtin).unwrap(), vec![Tier::Med]);
    assert_eq!(machine_model(&f, "med"), "model-user-med");
    assert_eq!(machine_model(&f, "low"), "model-ui-low", "UI-set tier with unchanged config must survive");

    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        f._dir.path().join("data/workspaces/isolated"),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures {
            enable_anti_slump: true,
            anti_slump_mode: harness_types::features::AntiSlumpMode::Subagent,
            enable_rationale: false,
            ..Default::default()
        })),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        Arc::clone(&f.service.permissions),
    );
    runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    runner.on_turn_context("config med regression".into(), Tier::Low);
    provider.push_med(vec![ModelEvent::TextDelta { text: "DIAG_USER_MED".into() }]);
    let cancel = CancellationToken::new();
    runner
        .execute(CallId::new("cm-1"), "bash".into(), json!({"cmd": "node -e \"process.exit(4)\""}), cancel.clone())
        .await;
    runner.execute(CallId::new("cm-2"), "bash".into(), json!({"cmd": "node -e \"process.exit(5)\""}), cancel).await;
    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["tier"], "med");
    assert_eq!(started[0]["model"], "model-user-med");

    // 之后界面再改 med，config 不变时重启（再次同步）不得覆盖。
    f.service
        .tier_set(&f.admin, command("ui-med", json!({"scope":"machine","tier":"med","primary":{"provider_id":"tiered","model_id":"model-high","default_thinking":"medium"}})))
        .await
        .unwrap();
    assert!(f.service.sync_config_tiers(&builtin).unwrap().is_empty());
    assert_eq!(machine_model(&f, "med"), "model-high");
}

#[harness_fixture_test::test]
async fn startup_can_name_the_tiers_whose_provider_is_gone() {
    let (f, _provider, _sid) = setup_tiered_fixture("auto_approve").await;
    assert!(f.service.tiers_without_provider().unwrap().is_empty());
    f.service
        .store
        .write_with(|tx, _| {
            Ok(tx.execute(
                "UPDATE tier_binding SET primary_provider_id='gone' WHERE scope='machine' AND tier='high'",
                [],
            )?)
        })
        .unwrap();
    assert_eq!(f.service.tiers_without_provider().unwrap(), [(Tier::High, "gone".to_owned())]);
}

/// Shipping a new default is not a config edit, so a tier set in the UI stays. Writing the old
/// default back into the config is one.
#[harness_fixture_test::test]
async fn a_new_shipped_default_is_not_a_config_edit() {
    let (f, _provider, _sid) = setup_tiered_fixture("auto_approve").await;
    let retired = tiered_bindings("model-low", "model-med");
    let current = tiered_bindings("model-high", "model-med");
    let shipped: Vec<_> = retired[..1].iter().chain(&current).cloned().collect();
    let sync = |config: &[TierBindingInfo]| {
        *f.service.default_bindings.lock().unwrap() = config.to_vec();
        f.service.sync_config_tiers(&shipped).unwrap()
    };
    f.service
        .tier_set(&f.admin, command("ui-low", json!({"scope":"machine","tier":"low","primary":{"provider_id":"tiered","model_id":"model-ui-low","default_thinking":"off"}})))
        .await
        .unwrap();
    for config in [&retired, &current] {
        assert!(sync(config).is_empty());
        assert_eq!(machine_model(&f, "low"), "model-ui-low");
    }
    assert_eq!(sync(&retired), vec![Tier::Low]);
    assert_eq!(machine_model(&f, "low"), "model-low");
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
    // 子代理现在可以 report（含附图），但仍不能嵌套 subagent；汇报只进子会话，不进父会话 tool.state。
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

fn override_child_window(f: &Fixture, model: &str) {
    f.service.registry.config_model_overrides.lock().unwrap().entry("tiered".into()).or_default().insert(
        model.into(),
        harness_providers::ModelCapabilityOverride { context_window: Some(4_000), ..Default::default() },
    );
    assert_eq!(f.service.registry.capabilities().model_context_window_override("tiered", model), Some(4_000));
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

fn initialize_rollover_file(f: &Fixture) {
    std::fs::write(f._dir.path().join("data/workspaces/isolated/rollover.txt"), "RECENT_TOOL_EVIDENCE").unwrap();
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

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_subagent_child_session_lifecycle_list_readonly_and_cleanup() {
    let f = Fixture::new();
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("clue.txt"), "CLUE_99").unwrap();
    let script = f._dir.path().join("claude-child-session-mock.mjs");
    std::fs::write(
        &script,
        r#"
import readline from 'node:readline';
const emit = (x) => console.log(JSON.stringify(x));
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    emit({ type: 'response', id: r.id, ok: true, result: { state: 'Idle', selfcheck: { sdk: { available: true, resume_session_at_supported: true }, cli: { available: false }, preferred_transport: 'sdk', warnings: [] } } });
    return;
  }
  emit({ type: 'response', id: r.id, ok: true, result: { accepted: true } });
  if (r.op !== 'send_turn') return;
  const env = Object.values(p.mcp_servers)[0].env;
  if (p.model === 'claude-low') {
    const mode = String(p.prompt ?? '').includes('FAIL_CHILD') ? 'fail' : 'ok';
    const res = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({
        call_id: mode === 'fail' ? 'cb-sub-fail' : 'cb-sub-ok',
        tool: 'subagent',
        arguments: {
          background: false, brief: mode === 'fail' ? 'FAIL_TASK_BRIEF' : 'OK_TASK_BRIEF',
          trigger_reason: mode === 'fail' ? '测试失败子会话' : '测试成功子会话',
          context: 'fresh',
          allow_write: false,
        },
      }),
    });
    const out = await res.json();
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-parent', uuid: 'p-' + mode, message: { content: [{ type: 'text', text: (out.ok ? 'PARENT_OK:' : 'PARENT_ERR:') + out.output }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-parent', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  } else {
    const readRes = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'cb-child-read', tool: 'read', arguments: { path: 'clue.txt' } }),
    });
    const readJson = await readRes.json();
    if (String(p.prompt ?? '').includes('FAIL_TASK_BRIEF')) {
      emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-child-fail', uuid: 'cf-1', message: { content: [
        { type: 'thinking', thinking: 'THINK_PARTIAL' },
        { type: 'text', text: 'PARTIAL_BEFORE_FAIL' },
      ] } } });
      emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-child-fail', is_error: true, result: 'mock child boom' } });
      emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
      return;
    }
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-child-ok', uuid: 'co-1', message: { content: [
      { type: 'thinking', thinking: 'THINK_OK' },
      { type: 'text', text: 'CHILD_OK:' + readJson.output },
    ] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-child-ok', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  }
});
"#,
    )
    .unwrap();

    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    for (tier_s, model, thinking) in
        [("low", "claude-low", ThinkingLevel::Off), ("med", "claude-med", ThinkingLevel::Medium)]
    {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("cb-cs-tier-{tier_s}"),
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
                "cb-cs-create",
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

    // 1. Success turn
    f.service
        .turn_send(
            &f.admin,
            command(
                "cb-cs-turn-1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "OK_CHILD"}]}),
            ),
        )
        .await
        .unwrap();
    let fin1 = f.finalized(&sid).await;
    assert!(fin1["text"].as_str().unwrap().contains("PARENT_OK:CHILD_OK:"), "{fin1}");

    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["child_session"], true);
    let ok_child_id = started[0]["child_id"].as_str().unwrap().to_owned();

    // Parent must NOT contain child's read tool.state
    let parent_reads: Vec<_> = f.events(&sid, "tool.state").into_iter().filter(|e| e["name"] == "read").collect();
    assert!(parent_reads.is_empty(), "child read leaked into parent tool.state: {parent_reads:?}");

    // Child stream must contain task, run.started, parts, read tool.state, assistant message.finalized, run.finished
    let child_msgs = f.events(&ok_child_id, "message.finalized");
    assert!(child_msgs.iter().any(|m| m["role"] == "user" && m["text"].as_str().unwrap().contains("OK_TASK_BRIEF")));
    assert!(child_msgs.iter().any(|m| m["role"] == "assistant"
        && m["complete"] == true
        && m["text"].as_str().unwrap().contains("CHILD_OK:")));
    let child_parts = f.events(&ok_child_id, "message.part");
    assert!(child_parts.iter().any(|p| p["kind"] == "reasoning" && p["text"] == "THINK_OK"));
    assert!(child_parts.iter().any(|p| p["kind"] == "text" && p["text"].as_str().unwrap().contains("CHILD_OK:")));
    let child_tools = f.events(&ok_child_id, "tool.state");
    assert!(child_tools.iter().any(|t| t["name"] == "read" && t["state"] == "running"));
    assert!(child_tools.iter().any(|t| t["name"] == "read" && t["state"] == "completed"));
    let child_fin = f.events(&ok_child_id, "run.finished");
    assert_eq!(child_fin.len(), 1);
    assert_eq!(child_fin[0]["status"], "succeeded");

    // 2. Failure turn
    f.service
        .turn_send(
            &f.admin,
            command(
                "cb-cs-turn-2",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "FAIL_CHILD"}]}),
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
    let started_all = f.events(&sid, "subagent.started");
    assert_eq!(started_all.len(), 2);
    let fail_child_id = started_all[1]["child_id"].as_str().unwrap().to_owned();
    let fail_fin = f.events(&fail_child_id, "run.finished");
    assert_eq!(fail_fin.len(), 1);
    assert_eq!(fail_fin[0]["status"], "failed");
    assert!(!f.events(&fail_child_id, "error.recorded").is_empty());

    // 3. session.list excludes child sessions; session.get & session.subagents expose them
    let list_ids: Vec<String> = f.service.session_list(json!({})).unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["session_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(list_ids, vec![sid.clone()]);

    let summary = f.service.session_get(json!({"session_id": sid, "include": "summary"})).unwrap();
    assert_eq!(summary["summary"]["subagent_count"], 2);

    let subs = f.service.session_subagents(json!({"session_id": sid})).unwrap();
    let items = subs["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["child_id"], fail_child_id);
    assert_eq!(items[0]["state"], "failed");
    assert_eq!(items[0]["trigger_reason"], "测试失败子会话");
    assert_eq!(items[1]["child_id"], ok_child_id);
    assert_eq!(items[1]["state"], "completed");
    assert_eq!(items[1]["tier"], "med");
    assert_eq!(items[1]["model"], "claude-med");
    assert_eq!(items[1]["child_session"], true);

    // 4. Non-API child session is strictly read-only
    let err_turn = f
        .service
        .turn_send(
            &f.admin,
            command("deny-child-turn", json!({"session_id": ok_child_id, "content": [{"type": "text", "text": "hi"}]})),
        )
        .await
        .unwrap_err();
    assert!(err_turn.to_string().contains("PRIVATE_SUBAGENT_SESSION"), "{err_turn}");
    let err_upd = f
        .service
        .session_update(
            &f.admin,
            command(
                "deny-child-upd",
                json!({"session_id": ok_child_id, "expected_seq": "1", "patch": {"title": "hack"}}),
            ),
        )
        .await
        .unwrap_err();
    assert!(err_upd.to_string().contains("PRIVATE_SUBAGENT_SESSION"), "{err_upd}");
    let err_ensure = f.service.ensure_session(&ok_child_id).err().unwrap();
    assert!(err_ensure.to_string().contains("PRIVATE_SUBAGENT_SESSION"), "{err_ensure}");

    // 5. Cascade archive & delete
    f.service
        .session_archive(
            &f.admin,
            command("arch-parent", json!({"session_id": sid, "expected_seq": f.seq(&sid), "archived": true})),
        )
        .await
        .unwrap();
    let child_state: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT state FROM session WHERE id=?1", [&ok_child_id], |r| r.get(0))?))
        .unwrap();
    assert_eq!(child_state, "archived");
    f.service.session_delete(&f.admin, command("del-parent", json!({"session_id": sid}))).await.unwrap();
    let remaining: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM session WHERE id IN (?1,?2,?3)",
                [&sid, &ok_child_id, &fail_child_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(remaining, 0);

    bridge.shutdown(Duration::from_secs(2)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_image_delivery_and_writable_tools_parity() {
    struct NoVisionProvider;
    impl RequestProvider for NoVisionProvider {
        fn capabilities(&self) -> RequestCapabilities {
            RequestCapabilities { supports_vision: false, ..RequestCapabilities::native_api(200_000) }
        }
        fn prepare(&self, _request: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
            Err(ProviderError::Transport { message: "unused".into(), retryable: false })
        }
        fn start(
            &self,
            _wire: WireRequest,
            _cancel: CancellationToken,
        ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
            Box::pin(async { Err(ProviderError::Transport { message: "unused".into(), retryable: false }) })
        }
    }

    let mut feat = HarnessFeatures::default();
    feat.tool_surface_mode = harness_types::ToolSurfaceMode::ClassicTools;
    feat.targeted_verify = true;
    feat.proof_carrying_patch = true;
    let ext = vec![json!({
        "name": "mcp__custom__ping",
        "description": "ping",
        "parameters": {"type": "object", "properties": {}, "additionalProperties": false}
    })];
    let writable = subagent::build_writable_subagent_schema(&feat, &ext);
    let writable_names: Vec<&str> =
        writable["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    for expected in [
        "read",
        "write",
        "edit",
        "glob",
        "grep",
        "bash",
        "browser",
        "verify_targets",
        "patch_proof",
        "run_code",
        "mcp__custom__ping",
    ] {
        assert!(writable_names.contains(&expected), "missing {expected} in {writable_names:?}");
    }
    assert!(writable_names.contains(&"report"), "subagents may report: {writable_names:?}");
    for forbidden in ["subagent", "effort", "history"] {
        assert!(!writable_names.contains(&forbidden), "unexpected {forbidden} in {writable_names:?}");
    }
    let api_writable = subagent::api::ChildSettings { readonly: false, max_rollovers: 2, native_claude: false }
        .schema_with_mcp(&feat, &ext);
    let api_names: Vec<&str> =
        api_writable["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(api_names.contains(&"run_code"));
    assert!(api_names.contains(&"mcp__custom__ping"));
    assert!(api_names.contains(&"report"), "API children may report: {api_names:?}");

    let f = Fixture::new();
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("clue.txt"), "CLUE_PARITY").unwrap();
    let png_bytes: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00,
        0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D,
        0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    std::fs::write(ws.join("pixel.png"), png_bytes).unwrap();

    let script = f._dir.path().join("claude-vision-parity-mock.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const emit = (x) => console.log(JSON.stringify(x));
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    emit({ type: 'response', id: r.id, ok: true, result: { state: 'Idle', selfcheck: { sdk: { available: true, resume_session_at_supported: true }, cli: { available: false }, preferred_transport: 'sdk', warnings: [] } } });
    return;
  }
  emit({ type: 'response', id: r.id, ok: true, result: { accepted: true } });
  if (r.op !== 'send_turn') return;
  const env = Object.values(p.mcp_servers)[0].env;
  const prompt = String(p.prompt ?? '');
  if (p.model === 'claude-low') {
    const mode = prompt.includes('NO_VISION') ? 'novision' : 'vision';
    const args = mode === 'vision'
      ? { background: false, brief: 'CHILD_VISION_PNG', context: 'fresh', allow_write: true }
      : { background: false, brief: 'CHILD_NOVISION_PNG', context: 'fresh', model: 'cb_novision/custom-novision', allow_write: false };
    const res = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'call-' + mode, tool: 'subagent', arguments: args }),
    });
    const out = await res.json();
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'p-' + mode, uuid: 'p-' + mode, message: { content: [{ type: 'text', text: out.output }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'p-' + mode, is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  } else {
    const headers = { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN };
    if (env.HARNESS_MCP_CATALOG) headers['X-Harness-Mcp-Catalog'] = env.HARNESS_MCP_CATALOG;
    const pngRes = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers,
      body: JSON.stringify({ call_id: 'img-read', tool: 'read', arguments: { path: 'pixel.png' } }),
    });
    const pngJson = await pngRes.json();
    const content = Array.isArray(pngJson.content) ? pngJson.content : [];
    const hasImage = content.some((b) => b.type === 'image' && b.mimeType === 'image/png' && typeof b.data === 'string' && b.data.length > 0);
    const hasPlaceholder = content.some((b) => b.type === 'text' && String(b.text).includes('模型不可见'));
    let runCodeText = 'SKIP';
    if (prompt.includes('CHILD_VISION_PNG')) {
      const rcRes = await fetch(env.HARNESS_MCP_ENDPOINT, {
        method: 'POST',
        headers,
        body: JSON.stringify({ call_id: 'rc-1', tool: 'run_code', arguments: { code: "return await h.read('clue.txt')" } }),
      });
      const rcJson = await rcRes.json();
      runCodeText = rcJson.ok ? rcJson.output : ('RC_ERR:' + rcJson.output);
    }
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'c-' + p.model, uuid: 'c-1', message: { content: [{ type: 'text', text: JSON.stringify({ hasImage, hasPlaceholder, runCodeText }) }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'c-' + p.model, is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  }
});
"#).unwrap();

    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    f.service.registry.register(ProviderEntry {
        id: "cb_novision".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb_nv".into(),
        models: vec!["custom-novision".into()],
        has_key: true,
        provider: Some(Arc::new(NoVisionProvider)),
    });
    for (tier_s, model, thinking) in
        [("low", "claude-low", ThinkingLevel::Off), ("med", "claude-med", ThinkingLevel::Medium)]
    {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("vis-tier-{tier_s}"),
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
                "vis-create",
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

    // Verify ToolGateway parent attachment fallback reads parent attachment cleanly
    let att_blob = f.service.store.put_blob(png_bytes, "image/png").unwrap();
    let sid_att = sid.clone();
    let png_len = png_bytes.len() as i64;
    f.service.store.write_with(move |tx, _| {
        tx.execute(
            "INSERT INTO attachment(id,session_id,blob_hash,name,media_type,bytes,created_at_ms,claimed) VALUES(?1,?2,?3,?4,?5,?6,?7,1)",
            ("att_parent_1", &sid_att, &att_blob.blake3, "parent_pic.png", "image/png", png_len, 1i64),
        )?;
        Ok(())
    }).unwrap();
    let att_path = f.service.store.attachment(&sid, "att_parent_1").unwrap().unwrap().path(&f.service.store);
    std::fs::create_dir_all(att_path.parent().unwrap()).unwrap();
    std::fs::write(&att_path, png_bytes).unwrap();
    let mut child_gw = ToolGateway::new(ws.clone(), f.service.store.clone(), feat.clone());
    child_gw.attach_session(WorkspaceId::new("isolated"), SessionId::new("child-att-test"));
    child_gw.set_fallback_attachment_session(sid.clone());
    let (_, imgs) = child_gw.call_tool_with_images("read", json!({"path": att_path.to_string_lossy()}), None).unwrap();
    assert_eq!(imgs.len(), 1);

    // 1. Vision-capable writable child
    f.service
        .turn_send(
            &f.admin,
            command(
                "vis-t1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "VISION"}]}),
            ),
        )
        .await
        .unwrap();
    let fin1 = f.finalized(&sid).await;
    let fin1_body = fin1["text"]
        .as_str()
        .unwrap()
        .rsplit_once("\n\n[subagent_dispatch: ")
        .expect("dispatch metadata separates the child answer")
        .0;
    let v1: Value = serde_json::from_str(fin1_body).unwrap();
    assert_eq!(v1["hasImage"], true, "{v1}");
    assert_eq!(v1["hasPlaceholder"], false, "{v1}");
    assert!(v1["runCodeText"].as_str().unwrap().contains("CLUE_PARITY"), "{v1}");

    let vision_child_id = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    assert!(
        f.events(&sid, "tool.state").into_iter().all(|t| t["name"] != "read"),
        "parent should not get child image tool.state"
    );
    assert!(f
        .events(&vision_child_id, "tool.state")
        .into_iter()
        .any(|t| t["name"] == "read" && t["images"].as_array().is_some_and(|a| a.len() == 1)));

    // 2. Non-vision child degrades gracefully without image block
    f.service
        .turn_send(
            &f.admin,
            command(
                "vis-t2",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "NO_VISION"}]}),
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
    let msgs = f.events(&sid, "message.finalized");
    let fin2 = msgs.into_iter().rfind(|m| m["role"] == "assistant" && m["complete"] == true).unwrap();
    let fin2_body = fin2["text"]
        .as_str()
        .unwrap()
        .rsplit_once("\n\n[subagent_dispatch: ")
        .expect("dispatch metadata separates the child answer")
        .0;
    let v2: Value = serde_json::from_str(fin2_body).unwrap();
    assert_eq!(v2["hasImage"], false, "{v2}");
    assert_eq!(v2["hasPlaceholder"], true, "{v2}");

    bridge.shutdown(Duration::from_secs(2)).await;
}

async fn start_claude_child_window_fixture(f: &Fixture, safety: bool) -> (Arc<ClaudeBridge>, String) {
    let script = f._dir.path().join("claude-child-window.mjs");
    std::fs::write(&script, r#"
import assert from 'node:assert/strict';
import fs from 'node:fs';
import readline from 'node:readline';
const catalogFile = new URL('./parent-catalog', import.meta.url);
const emit = x => console.log(JSON.stringify(x));
let round = 0, live;
readline.createInterface({ input: process.stdin }).on('line', async line => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    live = p.session_id;
    emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
    return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if (r.op !== 'send_turn') return;
  const env = p.mcp_servers.harness.env, config = p.context_handoff;
  assert.ok(config, 'Claude child must use the same SDK window controller as the parent');
  const headers = {'content-type':'application/json','x-harness-mcp-token':env.HARNESS_MCP_TOKEN,
    'x-harness-window-nonce':config.nonce,'x-harness-mcp-catalog':config.catalog_id};
  const post = async (url, body) => {
    const res = await fetch(url, {method:'POST',headers,body:JSON.stringify(body)});
    const data = await res.json();
    assert.ok(res.ok, JSON.stringify(data));
    return data;
  };
  const control = (op, args) => post(config.endpoint, {op,...args});
  const tool = (tool, args) => post(env.HARNESS_MCP_ENDPOINT, {tool,arguments:args});
  const observe = (native, tokens, request) => control('observe', {native,request,tokens});
  const ledger = async (task_id, text) => {
    const result = await tool('ledger_append', {task_id,title:task_id,status:'in_progress',text,next_step:'continue after ' + text});
    assert.ok(!result.is_error, JSON.stringify(result));
    return JSON.parse(result.output).seq;
  };
  const frame = (native, text, uuid) => emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,uuid,message:{content:[{type:'text',text}]}}});
  let native, text, exhausted = false;
  await control('enabled');
  if (__SAFETY__ && config.on_resume) {
    if (!config.safety_switch) {
      native = 'child-blocked';
      await observe(native, 1024, 'before-block');
      const result = await tool('read', {path:'rollover.txt'});
      assert.match(result.output, /RECENT_TOOL_EVIDENCE/);
      await ledger('child-only', 'READ_COMPLETED');
      await control('complete', {normal:false});
      emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:true,result_text:'safeguards flagged this message'}});
      emit({type:'event',event:'state_changed',data:{to:'Idle'}});
      return;
    }
    const plan = await control('prepare_safety', {native:'child-blocked'});
    assert.equal(plan.switch, true, JSON.stringify(plan));
    assert.match(plan.prompt, /READ_COMPLETED/);
    assert.match(plan.prompt, /RECENT_TOOL_EVIDENCE/);
    native = 'child-retried';
    assert.equal((await control('commit', {native, token:plan.token, system_prompt:p.system_prompt})).committed, true);
    emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id:'child-blocked'}});
    await observe(native, 1024, 'after-block');
    text = 'CONTINUED_AFTER_HANDOFF';
  } else if (!/FORKED_READONLY|FOLLOW_UP/.test(String(p.prompt))) {
    native = 'parent-native';
    await observe(native, 1024, 'p-' + ++round);
    const resume = String(p.prompt).match(/^RESUME:(.+)$/);
    if (!resume) {
      const tools = (await (await fetch(env.HARNESS_MCP_ENDPOINT, {headers})).json()).tools;
      const budget = tools.find(t => t.name === 'subagent').inputSchema.properties.max_rollovers;
      assert.deepEqual([budget.type, budget.minimum, budget.default, budget.maximum], ['integer', 0, 12, undefined]);
      fs.writeFileSync(catalogFile, JSON.stringify({id:config.catalog_id, system:p.system_prompt}));
      await ledger('parent-only', 'PARENT_LEDGER_ONLY');
    }
    const delegated = await tool('subagent', resume
      ? {resume:resume[1],brief:'FOLLOW_UP',background:false}
      : {context:'fork',brief:'FORKED_READONLY',allow_write:false,max_rollovers:4,background:false});
    text = delegated.output;
  } else if (String(p.prompt).includes('FOLLOW_UP')) {
    // Only the persisted restore ID is available when no keeper owns a process.
    assert.equal(live, 'child-native-5');
    fs.writeFileSync(new URL('./resume-window-options', import.meta.url), JSON.stringify({tokens:config.resume_input_tokens}));
    assert.match(String(p.prompt), /上次是被换窗上限中断的/);
    native = live;
    // The exhausted window is far past the force line: it must switch before the first request.
    const early = await control('prepare_resume', {native});
    assert.equal(early.switch, true, JSON.stringify(early));
    assert.match(early.prompt, /FOLLOW_UP/);
    assert.match(early.prompt, /CHILD_LEDGER_5/);
    assert.match(early.prompt, /Earlier conversation of this subagent[^]*FORKED_READONLY/);
    native = 'child-native-resumed';
    assert.equal((await control('commit', {native, token:early.token, system_prompt:p.system_prompt})).committed, true);
    emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id:live}});
    await observe(native, 1024, 'child-resume');
    assert.deepEqual(await control('prepare_resume', {native}), {switch:false});
    const notes = await tool('ledger_read', {task_id:'child-only'});
    assert.match(notes.output, /CHILD_LEDGER_5/);
    assert.equal(JSON.parse((await tool('context', {action:'status'})).output).rollovers, undefined);
    await ledger('child-only', 'CHILD_LEDGER_FOLLOWUP');
    frame(native, 'STALE_RESUME_WINDOW', 'old-resume-text');
    assert.match((await tool('context', {action:'new'})).output, /requested/);
    const plan = await control('prepare', {native});
    assert.equal(plan.switch, true, JSON.stringify(plan));
    const previous_session_id = native;
    native = 'child-native-6';
    assert.equal((await control('commit', {native, token:plan.token, system_prompt:p.system_prompt})).committed, true);
    emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id}});
    await observe(native, 1024, 'follow-up-new-window');
    text = 'RESUMED_FROM_LATEST_WINDOW';
  } else {
    const parent = JSON.parse(fs.readFileSync(catalogFile, 'utf8'));
    assert.equal(config.catalog_id, parent.id, 'fork pins the parent SDK catalog verbatim');
    assert.equal(p.system_prompt, parent.system, 'fork preserves the parent system prefix');
    const notes = await tool('ledger_read', {});
    assert.doesNotMatch(notes.output, /PARENT_LEDGER_ONLY/);
    assert.equal((await fetch(env.HARNESS_MCP_ENDPOINT, {method:'POST',headers,
      body:JSON.stringify({tool:'write',arguments:{path:'blocked.txt',content:'no'}})})).status, 400);
    native = 'child-native-1';
    for (let n = 1; n <= 5; ++n) {
      await observe(native, 1024, 'start-' + n);
      const status = JSON.parse((await tool('context', {action:'status'})).output);
      // Remaining rollovers stay hidden until the hard cap is near.
      assert.equal(status.rollovers, n > 2 ? n - 1 : undefined);
      assert.equal(status.max_rollovers, n > 2 ? 4 : undefined);
      const seq = await ledger('child-only', 'CHILD_LEDGER_' + n);
      const history = await tool('history', {action:'read',seq});
      assert.equal(JSON.parse(history.output).records[0].original.task_id, 'child-only');
      frame(native, n === 5 ? 'LATEST_WINDOW_TEXT' : 'STALE_WINDOW_' + n, 'child-text-' + n);
      if (n < 5) {
        assert.match((await tool('context', {action:'new'})).output, /requested/);
        const plan = await control('prepare', {native});
        assert.equal(plan.switch, true, JSON.stringify(plan));
        assert.match(plan.prompt, /FORKED_READONLY/);
        const previous_session_id = native;
        native = 'child-native-' + (n + 1);
        assert.equal((await control('commit', {native, token:plan.token, system_prompt:p.system_prompt})).committed, true);
        emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id}});
      } else {
        assert.equal((await control('prepare', {native})).budget_exhausted, undefined);
        await observe(native, 10_000_000, 'force-after-budget');
        const plan = await control('prepare', {native});
        assert.equal(plan.switch, false);
        assert.equal(plan.budget_exhausted, true);
        exhausted = true;
      }
    }
  }
  if (text) frame(native, text, 'final-' + round);
  await control('complete', {normal:!exhausted});
  emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:false,batch_boundary_end:exhausted}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#.replace("__SAFETY__", if safety { "true" } else { "false" })).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    for (tier, model) in [("low", "claude-low"), ("med", "claude-med")] {
        f.service.tier_set(&f.admin, command(&format!("claude-window-{tier}"), json!({
            "scope":"machine","tier":tier,"primary":{"provider_id":"cb","model_id":model,"default_thinking":"off"}
        }))).await.unwrap();
    }
    let sid = f.service.session_create(&f.admin, command("claude-window-create", json!({
        "workspace_id":"isolated","baseline_tier":"low","policy_id":"auto_approve",
        "features_override":{"enable_claude_in_turn_handoff":true,"enable_skeletal_handoff":true,"enable_rationale":false,"tool_surface_mode":"classic_tools"}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service
        .turn_send(
            &f.admin,
            command(
                "claude-window-first",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Delegate test"}]
                }),
            ),
        )
        .await
        .unwrap();
    (bridge, sid)
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_child_safety_switch_preserves_tool_result_and_ledger() {
    let f = Fixture::new();
    std::fs::create_dir_all(f._dir.path().join("data/workspaces/isolated")).unwrap();
    initialize_rollover_file(&f);
    let (bridge, sid) = start_claude_child_window_fixture(&f, true).await;
    let reply = f.finalized(&sid).await;
    assert!(reply["text"].as_str().unwrap().contains("CONTINUED_AFTER_HANDOFF"), "{reply}");
    let started = f.events(&sid, "subagent.started");
    let child = started[0]["child_id"].as_str().unwrap();
    assert_eq!(f.events(child, "context.bridge_handoff").len(), 1);
    assert_eq!(f.events(child, "context.bridge_action").iter().filter(|a| a["name"] == "read").count(), 1);
    assert!(f.events(&sid, "context.bridge_handoff").is_empty());
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_claude_sdk_fork_rollovers_keep_private_ledger_and_resume_latest() {
    let f = Fixture::new();
    let (bridge, sid) = start_claude_child_window_fixture(&f, false).await;
    let reply = f.finalized(&sid).await;
    let text = reply["text"].as_str().unwrap();
    assert!(
        text.contains("子代理换窗预算已用尽（4 次）")
            && text.contains("LATEST_WINDOW_TEXT")
            && text.contains("CHILD_LEDGER_5"),
        "{text}"
    );
    assert!(!text.contains("STALE_WINDOW_") && !text.contains("PARENT_LEDGER_ONLY"), "{text}");
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    let notes = |id: &str| {
        f.service
            .store
            .read_with(|c| {
                let mut q =
                    c.prepare("SELECT content FROM ledger_note WHERE session_id=?1 ORDER BY created_at_ms,rowid")?;
                let rows = q.query_map([id], |r| r.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .unwrap()
    };
    let parent_notes = notes(&sid);
    assert_eq!(parent_notes.len(), 1);
    assert!(parent_notes[0].contains("PARENT_LEDGER_ONLY"));
    let child_notes = notes(&child);
    assert_eq!(child_notes.len(), 5, "{child_notes:?}");
    assert!(child_notes.iter().all(|n| n.contains("CHILD_LEDGER_") && !n.contains("PARENT_LEDGER_ONLY")));
    assert!(f.events(&sid, "context.bridge_handoff").is_empty());
    assert_eq!(f.events(&child, "context.bridge_handoff").len(), 4);
    let budget_events = f.events(&child, "context.bridge_handoff_budget_exhausted");
    assert_eq!(budget_events.len(), 1);
    assert_eq!(budget_events[0]["request"], "force-after-budget");
    assert_eq!(budget_events[0]["native"], "child-native-5");
    assert_eq!(budget_events[0]["rollovers"], 4);
    assert!(f.service.registry.agy_mcp().session_env(&child).is_err());
    assert_eq!(
        load_backend_resume(&f.service.store, "claude-bridge", &child).unwrap().as_deref(),
        Some("child-native-5")
    );

    f.service
        .turn_send(
            &f.admin,
            command(
                "claude-window-resume",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":format!("RESUME:{child}")}]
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
    let options: Value =
        serde_json::from_slice(&std::fs::read(f._dir.path().join("resume-window-options")).unwrap()).unwrap();
    assert_eq!(options["tokens"], 10_000_000, "host must avoid transcript sampling on SDK resume");
    let messages = f.events(&sid, "message.finalized");
    assert!(
        messages.iter().any(|e| e["text"].as_str().is_some_and(|s| s.starts_with("RESUMED_FROM_LATEST_WINDOW")
            && s.contains(&child)
            && !s.contains("STALE_RESUME_WINDOW")
            && !s.contains("subagent_resume_fallback"))),
        "parent output: {:?}",
        messages.last().map(|e| &e["text"])
    );
    assert_eq!(f.events(&child, "context.bridge_handoff").len(), 6);
    assert_eq!(
        load_backend_resume(&f.service.store, "claude-bridge", &child).unwrap().as_deref(),
        Some("child-native-6")
    );
    assert_eq!(notes(&sid), parent_notes);
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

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

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_review_subagents_share_prefix_with_fresh_context_and_tail_perspective() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    f.service
        .session_update(
            &f.admin,
            command(
                "ultra-on",
                json!({
                    "session_id": sid, "expected_seq": f.seq(&sid), "patch": { "ultra": true }
                }),
            ),
        )
        .await
        .unwrap();

    let shared_brief = "请审查 crates/server/src/usage.rs 的变更逻辑，确认不存在空值或时间解析遗漏。";
    provider.push_low(tool_call_events(
        "rev-sec",
        "subagent",
        json!({"background": false, "brief": shared_brief, "perspective": "security", "allow_write": false}),
    ));
    provider.push_med(vec![ModelEvent::TextDelta { text: "security ok".into() }]);
    provider.push_low(tool_call_events(
        "rev-bnd",
        "subagent",
        json!({"background": false, "brief": shared_brief, "perspective": "边界与并发", "allow_write": false}),
    ));
    provider.push_med(vec![ModelEvent::TextDelta { text: "boundary ok".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "reviews complete".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "ultra-review-dispatch",
                json!({
                    "session_id": sid, "skip_prefetch": true,
                    "content": [{"type": "text", "text": "run ultra review"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "reviews complete");

    let reqs = provider.take_requests();
    let child_reqs: Vec<&PreparedRequest> = reqs.iter().filter(|r| r.run_id.as_str().contains("subagent")).collect();
    assert_eq!(child_reqs.len(), 2);

    // 1. Clean context: fresh system layers are identical across reviewers and exclude parent's Ultra suffix.
    assert_eq!(child_reqs[0].system_layers, child_reqs[1].system_layers);
    assert!(!child_reqs[0].system_layers.iter().any(|l| l.contains("Ultra 模式 · 编排规则")));

    // 2. Shared brief prefix is identical; perspective difference appears only at the tail.
    let prompt0 = match &child_reqs[0].messages[0].blocks[0] {
        Block::Text { text } => text.as_str(),
        _ => panic!("expected text"),
    };
    let prompt1 = match &child_reqs[1].messages[0].blocks[0] {
        Block::Text { text } => text.as_str(),
        _ => panic!("expected text"),
    };
    assert!(prompt0.starts_with(shared_brief));
    assert!(prompt1.starts_with(shared_brief));
    assert!(prompt0.contains("[审查视角：安全（security）]"));
    assert!(prompt1.contains("[审查视角：边界与并发（boundary_concurrency）]"));
    assert_eq!(prompt0.find(shared_brief), Some(0));
    assert_eq!(prompt1.find(shared_brief), Some(0));
    assert!(prompt0.find("[审查视角：").unwrap() > shared_brief.len());
    assert!(prompt1.find("[审查视角：").unwrap() > shared_brief.len());

    // 3. Recorded subagent.started events confirm fresh context.
    let started: Vec<Value> = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 2);
    assert_eq!(started[0]["context"], "fresh");
    assert_eq!(started[1]["context"], "fresh");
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

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_bare_model_routes_to_matching_provider_instead_of_tier() {
    let (f, parent, sid) = setup_tiered_fixture("auto_approve").await;
    let other = Arc::new(RecordingSubagentProvider::default());
    f.service.registry.register(ProviderEntry {
        id: "other".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["claude-opus-5-5".into()],
        has_key: true,
        provider: Some(other.clone()),
    });
    parent.push_low(tool_call_events(
        "delegate",
        "subagent",
        json!({
            "background":false, "context":"fresh", "task":"check route", "tier":"xhigh", "model":"claude-opus-5-5"
        }),
    ));
    parent.push_low(vec![ModelEvent::TextDelta { text: "PARENT_DONE".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "bare-route",
                json!({
                    "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"delegate"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_DONE");
    assert!(parent.take_requests().iter().all(|r| r.session_id.as_str() == sid));
    let requests = other.take_requests();
    assert!(requests.iter().any(|r| r.provider_id.as_str() == "other" && r.model_id == "claude-opus-5-5"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_unknown_model_or_provider_fails_before_dispatch() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let invalid = ["no-such-model", "missing/model-high", "tiered/no-such-model"];
    for model in invalid {
        provider.push_low(tool_call_events(
            model,
            "subagent",
            json!({
                "background":false, "context":"fresh", "task":"check route", "tier":"high", "model":model
            }),
        ));
    }
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_DONE".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "bad-route",
                json!({
                    "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"delegate"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_DONE");
    assert!(f.events(&sid, "subagent.started").is_empty());
    let requests = provider.take_requests();
    assert!(requests.iter().all(|r| r.session_id.as_str() == sid));
    let received = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    for model in invalid {
        assert!(received.contains(&format!("Unknown or unavailable subagent model '{model}'")), "{received}");
    }
    assert!(received.contains("provider/model"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_fork_rejects_conflicting_route_options_before_starting_child() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(tool_call_events(
        "bad-fork",
        "subagent",
        json!({
            "background":false,"task":"conflicting fork","tier":"high","model":"tiered/model-high","thinking":"max"
        }),
    ));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_RECOVERED".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "fork-conflict",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"delegate"}]}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_RECOVERED");
    assert!(f.events(&sid, "subagent.started").is_empty());
    let requests = provider.take_requests();
    assert!(requests.iter().all(|r| r.session_id.as_str() == sid));
    let received = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(received.contains("conflicting tier, model, thinking") && received.contains("context=fresh"), "{received}");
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
async fn ultra_dispatch_snapshots_actual_route_and_resume_never_reapplies_defaults() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let root = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [&root],
            )?;
            Ok(())
        })
        .unwrap();
    // The synthetic runner is invoked directly; a real request registers its channel before tools run.
    f.service.registry.agy_mcp().set_team_access(&sid, true, false, false);
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let admit = |call: &str, args: Value| {
        runner.dispatch_subagent(CallId::new(call), args, CancellationToken::new(), Some(RunId::new("synthetic-board")))
    };
    // The report of a card wakes its parent, and each step of that turn sets the team access of the session anew.
    // A card dispatched in the middle of the turn would be refused.
    async fn completed(f: &Fixture, parent: &str, result: ToolExecResult) -> String {
        assert!(!result.is_error, "{}", result.output);
        let id = result.output.rsplit("[subagent_id: ").next().unwrap().trim_end_matches(']').to_owned();
        let reports = "SELECT COUNT(*) FROM job_notification WHERE session_id=?1";
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.service.registry.subagent_runs.lock().unwrap().contains_key(&id)
                || f.service
                    .store
                    .read_with(|db| Ok(db.query_row(reports, [parent], |r| r.get::<_, usize>(0))?))
                    .unwrap()
                    > f.events(parent, "run.finished").len()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("synthetic child settled");
        id
    }
    let snapshots = |id: &str| {
        f.service
            .store
            .read_with(|db| {
                let mut q = db.prepare(
                    "SELECT json_array(json_extract(spec_json,'$.tier'),json_extract(spec_json,'$.provider_id'),
            json_extract(spec_json,'$.model_id'),json_extract(spec_json,'$.thinking')) FROM job
            WHERE kind='subagent' AND json_extract(spec_json,'$.child_id')=?1 ORDER BY rowid",
                )?;
                let rows = q.query_map([id], |r| r.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .unwrap()
    };
    let first = completed(&f, &sid, admit("new", json!({"kind":"one_shot","task":"First synthetic card"})).await).await;
    let low = json!(["low", "tiered", "model-low", "off"]).to_string();
    let med = json!(["med", "tiered", "model-med", "medium"]).to_string();
    let high = json!(["high", "tiered", "model-high", "high"]).to_string();
    assert_eq!(snapshots(&first), [low.clone()]);
    // A mutable child-session selector isn't the historical job's actual selector.
    let mutable = first.clone();
    f.service.store.write_with(move |tx,_| {
        tx.execute("UPDATE session SET backend_id='other',model_id='different',active_tier='xhigh',current_thinking='high',
            settings_json=json_set(settings_json,'$.tier','xhigh') WHERE id=?1",[mutable])?;
        Ok(())
    }).unwrap();

    f.service.features_set(&f.admin, command("role-defaults",json!({"scope":"machine",
        "ultra_default_tiers":{"main":"high","lead":"med","one_shot":"high","resident":"med","review":"high"}
    }))).await.unwrap();
    f.service.registry.register(ProviderEntry {
        id: "other".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["different".into()],
        has_key: true,
        provider: Some(provider),
    });
    f.service
        .tier_set(
            &f.admin,
            command(
                "new-low",
                json!({"scope":"machine","tier":"low",
        "primary":{"provider_id":"other","model_id":"different","default_thinking":"high"}}),
            ),
        )
        .await
        .unwrap();

    for (call, tier) in [("same", None), ("overridden", Some("med")), ("inherit-override", None)] {
        let result = admit(call, json!({"resume":first,"tier":tier,"task":"Continue card"})).await;
        assert_eq!(completed(&f, &sid, result).await, first);
    }
    assert_eq!(snapshots(&first), [low.clone(), low, med.clone(), med.clone()]);
    for (args, why) in [
        (json!({"resume":first,"tier":"low","task":"Continue"}), "provider"),
        (json!({"resume":first,"model":"other/different","task":"Continue"}), "provider"),
        (json!({"resume":first,"kind":"lead","task":"Continue"}), "inherits"),
    ] {
        let result = admit("blocked", args).await;
        assert!(result.is_error && result.output.contains(why), "{}", result.output);
    }
    assert_eq!(snapshots(&first).len(), 4, "no rejected override created a job");
    let next = completed(&f, &sid, admit("next", json!({"kind":"one_shot","task":"New default"})).await).await;
    let explicit = completed(
        &f,
        &sid,
        admit("explicit", json!({"kind":"one_shot","tier":"med","task":"Explicit override"})).await,
    )
    .await;
    assert_eq!(snapshots(&next), [high.clone()]);
    assert_eq!(snapshots(&explicit), [med]);
    let review =
        completed(&f, &sid, admit("old-lens", json!({"perspective":"correctness","task":"Review fixture"})).await)
            .await;
    assert_eq!(snapshots(&review), [high], "legacy Ultra lenses also use the review default");
    assert_eq!(
        f.service.store.read_with(|db| harness_store::team::kind_for_card(db, &review)).unwrap(),
        Some(harness_store::team::TeamKind::Review),
        "a fresh background lens retains identity on resume"
    );
    let denied = admit("review-reroute", json!({"resume":review,"tier":"low","task":"Follow up"})).await;
    assert!(denied.is_error && denied.output.contains("provider"), "{}", denied.output);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_accepted_lead_can_collect_member_report_without_reopening_its_card() {
    let (f, p, sid) = setup_tiered_fixture("auto_approve").await;
    let root = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [root],
            )?;
            Ok(())
        })
        .unwrap();
    f.service.registry.agy_mcp().set_team_access(&sid, true, false, false);
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let call = |id: &str, args: Value| {
        runner.dispatch_subagent(CallId::new(id), args, CancellationToken::new(), Some(RunId::new("synthetic-board")))
    };
    p.push_med(tool_call_events(
        "member",
        "subagent",
        json!({"kind":"one_shot","tier":"high","task":"Check contract"}),
    ));
    p.push_med(tool_call_events("verify", "bash", json!({"cmd":"node --version","cwd":"."})));
    p.push_med(vec![ModelEvent::TextDelta { text: "Lead complete".into() }]);
    let release = Arc::new(tokio::sync::Notify::new());
    p.high_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        release.clone(),
        vec![ModelEvent::TextDelta { text: "SYNTHETIC_LATE_REPORT".into() }],
    ));
    let first = call(
        "start",
        json!({"kind":"lead","task":"Lead fixture","team_card":{"acceptance":{
        "kind":"named_test","command":"node --version","cwd":"."}}}),
    )
    .await;
    assert!(!first.is_error, "{}", first.output);
    let id = first.output.rsplit("[subagent_id: ").next().unwrap().trim_end_matches(']').to_owned();
    let wait = |id: String| {
        let registry = f.service.registry.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while registry.subagent_runs.lock().unwrap().contains_key(&id) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    let member = ultra_api::wait_for_ultra_card(&f, &id, "one_shot").await;
    p.push_med(vec![ModelEvent::TextDelta { text: "Lead processed the member result".into() }]);
    release.notify_one();
    wait(member).await;
    wait(id.clone()).await;
    let accepted_job = || {
        f.service
            .store
            .read_with(|db| {
                Ok(db.query_row(
                    "SELECT job_id FROM team_cards WHERE child=?1 AND card_state='accepted'",
                    [&id],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .unwrap()
    };
    let original = accepted_job();
    p.push_med(tool_call_events("get-member", "subagent", json!({"action":"list"})));
    p.push_med(tool_call_events("new-member", "subagent", json!({"kind":"resident","task":"Should not admit"})));
    p.push_med(vec![ModelEvent::TextDelta { text: "Collected".into() }]);
    let second = call("collect", json!({"resume":id,"task":"Collect member result"})).await;
    assert!(!second.is_error, "{}", second.output);
    wait(id.clone()).await;
    assert_eq!(accepted_job(), original);
    assert_eq!(
        f.service
            .store
            .read_with(|db| Ok(db.query_row(
                "SELECT count(*) FROM session WHERE parent_session_id=?1",
                [&id],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap(),
        1
    );
    let requests = p.take_requests();
    let reports: Vec<_> = requests
        .iter()
        .filter(|r| r.session_id.as_str() == id)
        .flat_map(|r| &r.messages)
        .flat_map(|m| &m.blocks)
        .collect();
    // The member report reaches the lead once (its wake); a later list must not repeat an already-delivered report.
    assert!(
        requests
            .iter()
            .filter(|r| r.session_id.as_str() == id)
            .any(|r| format!("{:?}", r.messages).contains("SYNTHETIC_LATE_REPORT")),
        "member report was delivered to the lead"
    );
    assert!(reports.iter().any(|b| matches!(b,Block::ToolResult{call_id,content,is_error:false,..}
        if call_id.as_str()=="get-member" && !content.contains("SYNTHETIC_LATE_REPORT"))));
    assert!(reports.iter().any(|b| matches!(b,Block::ToolResult{call_id,is_error:true,..}
        if call_id.as_str()=="new-member")));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_failed_member_wake_is_not_acknowledged_and_explicit_resume_retries_same_route() {
    let (f, p, sid) = setup_tiered_fixture("auto_approve").await;
    let late_provider = Arc::new(RecordingSubagentProvider::default());
    f.service.registry.register(ProviderEntry {
        id: "synthetic-late".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["model-late".into()],
        has_key: true,
        provider: Some(late_provider.clone()),
    });
    f.service
        .tier_set(
            &f.admin,
            command(
                "late-tier",
                json!({"scope":"machine","tier":"xhigh",
        "primary":{"provider_id":"synthetic-late","model_id":"model-late","default_thinking":"off"}}),
            ),
        )
        .await
        .unwrap();
    let root = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [root],
            )?;
            Ok(())
        })
        .unwrap();
    f.service.registry.agy_mcp().set_team_access(&sid, true, false, false);
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let call = |id: &str, args: Value| {
        runner.dispatch_subagent(CallId::new(id), args, CancellationToken::new(), Some(RunId::new("synthetic-board")))
    };
    let wait = |lead: String| {
        let registry = f.service.registry.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while registry.subagent_runs.lock().unwrap().contains_key(&lead) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("lead settled");
        }
    };
    p.push_med(tool_call_events(
        "member",
        "subagent",
        json!({"kind":"one_shot","tier":"high","task":"Check synthetic build"}),
    ));
    p.push_med(tool_call_events(
        "later-member",
        "subagent",
        json!({"kind":"resident","tier":"xhigh","task":"Check second synthetic build"}),
    ));
    p.push_med(vec![ModelEvent::TextDelta { text: "Initial lead report".into() }]);
    p.push_med_error(ProviderError::Protocol { message: "synthetic wake rejected".into() });
    p.push_high(vec![ModelEvent::TextDelta { text: "SYNTHETIC_RETRY_RECEIPT".into() }]);
    let release = Arc::new(tokio::sync::Notify::new());
    late_provider.low_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        release.clone(),
        vec![ModelEvent::TextDelta { text: "SYNTHETIC_REMAINING_MEMBER".into() }],
    ));
    let first = call("lead", json!({"kind":"lead","task":"Lead fixture"})).await;
    assert!(!first.is_error, "{}", first.output);
    let lead = first.output.rsplit("[subagent_id: ").next().unwrap().trim_end_matches(']').to_owned();
    wait(lead.clone()).await;
    let notice = f
        .service
        .store
        .list_undelivered_job_notifications(Some(&lead))
        .unwrap()
        .into_iter()
        .find(|row| row.kind == "job.subagent")
        .expect("failed wake left the member report undelivered");
    assert!(notice.payload.contains("SYNTHETIC_RETRY_RECEIPT"));
    let only_lead = |r: &&PreparedRequest| r.session_id.as_str() == lead;
    let latest_text = |r: &PreparedRequest| {
        r.messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .unwrap()
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    let first = p.take_requests();
    let failed: Vec<_> = first.iter().filter(only_lead).collect();
    assert_eq!(failed.len(), 4, "the failure must not spin up another automatic retry");
    assert_eq!(failed.iter().map(|r| &r.run_id).collect::<std::collections::HashSet<_>>().len(), 2);
    assert_eq!(latest_text(failed[3]).matches("<task-notification>").count(), 1);
    assert_eq!(latest_text(failed[3]).matches("<result>SYNTHETIC_RETRY_RECEIPT</result>").count(), 1);
    assert_eq!(
        f.service.session_subagents(json!({"session_id":sid,"include_team_board":true})).unwrap()["team_board"]
            ["cards"][0]["card_state"],
        "needs_work"
    );

    p.push_med(vec![ModelEvent::TextDelta { text: "Explicit resume accepted".into() }]);
    p.push_med(vec![ModelEvent::TextDelta { text: "Member report processed on the same route".into() }]);
    p.push_med(vec![ModelEvent::TextDelta { text: "Remaining member processed".into() }]);
    let resumed = call("resume", json!({"resume":lead,"task":"Continue the lead"})).await;
    assert!(!resumed.is_error, "{}", resumed.output);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if f.service.store.get_job_notification(&notice.id).unwrap().unwrap().delivered_at.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("explicit resume processes first report before the other member finishes");
    release.notify_one();
    wait(lead.clone()).await;
    let resumed_calls = p.take_requests();
    let resumed: Vec<_> = resumed_calls.iter().filter(only_lead).collect();
    assert_eq!(resumed.len(), 3, "one explicit resume, the pending report, and the other member from the old actor");
    assert_eq!(resumed.iter().map(|r| &r.run_id).collect::<std::collections::HashSet<_>>().len(), 3);
    let copies = |r: &PreparedRequest| {
        r.messages
            .iter()
            .flat_map(|m| &m.blocks)
            .map(|b| match b {
                Block::Text { text } => text.matches("<result>SYNTHETIC_RETRY_RECEIPT</result>").count(),
                _ => 0,
            })
            .sum::<usize>()
    };
    assert_eq!(copies(resumed[0]), 0, "the failed wake must not leak into explicit resume's context");
    assert_eq!(copies(resumed[1]), 1, "the retry appends the durable notice once");
    assert_eq!(latest_text(resumed[2]).matches("<result>SYNTHETIC_REMAINING_MEMBER</result>").count(), 1);
    assert_eq!(latest_text(resumed[1]).matches("<result>SYNTHETIC_RETRY_RECEIPT</result>").count(), 1);
    assert_eq!(
        (resumed[1].provider_id.as_str(), resumed[1].model_id.as_str(), resumed[1].tier),
        ("tiered", "model-med", Tier::Med)
    );
    assert!(f.service.store.get_job_notification(&notice.id).unwrap().unwrap().delivered_at.is_some());
}

fn main_window_step(number: u64, tokens: u64, name: &str, input: Value) -> Vec<ModelEvent> {
    let mut events = tool_call_events(&format!("main-{number}"), name, input);
    events.insert(0, ModelEvent::ContextSnapshot { input_tokens: tokens });
    events
}

/// Runs a main API session against a 4k window and returns its requests and switch count.
async fn run_main_window(steps: Vec<Vec<ModelEvent>>) -> (Vec<PreparedRequest>, usize) {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    override_child_window(&f, "model-low");
    initialize_rollover_file(&f);
    for step in steps {
        provider.push_low(step);
    }
    provider.push_low(vec![ModelEvent::TextDelta { text: "main-done".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "main-window",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"MAIN_WINDOW_TASK"}]}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "main-done");
    let switches = f.events(&sid, "context.activated").iter().filter(|e| e["reason"] == "skeletal_handoff").count();
    (provider.take_requests(), switches)
}

fn read_step(number: u64, tokens: u64) -> Vec<ModelEvent> {
    main_window_step(number, tokens, "read", json!({"path":"rollover.txt"}))
}

fn ledger_step(number: u64, tokens: u64) -> Vec<ModelEvent> {
    main_window_step(
        number,
        tokens,
        "ledger_append",
        json!({"task_id":"t","title":"Task","status":"in_progress",
        "text":"Did part one","next_step":"Do part two","standing":"MAIN_STANDING_RULE"}),
    )
}

fn request_text(request: &PreparedRequest) -> String {
    serde_json::to_string(&(&request.system_layers, &request.messages)).unwrap()
}

const NEED_LEDGER_TEXT: &str = "Ledger is stale. Call ledger_append";
const HANDOFF_TEXT: &str = "[Harness context handoff: continue the current task]";

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_api_window_asks_for_the_ledger_before_a_forced_switch() {
    let (requests, switches) = run_main_window(vec![read_step(1, 3_650), ledger_step(2, 3_650)]).await;
    assert_eq!((requests.len(), switches), (3, 1));
    let second = request_text(&requests[1]);
    assert!(second.contains(NEED_LEDGER_TEXT) && !second.contains(HANDOFF_TEXT), "{second}");
    assert_eq!(requests[0].system_layers, requests[1].system_layers);
    assert_eq!(requests[0].tools_schema, requests[1].tools_schema);
    let context =
        requests[0].tools_schema["tools"].as_array().unwrap().iter().find(|t| t["name"] == "context").unwrap();
    assert_eq!(context["parameters"]["properties"]["action"]["enum"], json!(["status", "new"]));
    let third = request_text(&requests[2]);
    for part in [
        HANDOFF_TEXT,
        "Task ledger (latest per task)",
        "Current disk anchors",
        "Recent completed actions",
        "Now carry out the next authorized unfinished step",
        "MAIN_WINDOW_TASK",
    ] {
        assert!(third.contains(part), "missing {part}: {third}");
    }
    assert_eq!(third.matches("MAIN_STANDING_RULE").count(), 1, "{third}");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_api_window_delays_a_forced_switch_only_once() {
    let (requests, switches) = run_main_window(vec![read_step(1, 3_650), read_step(2, 3_650)]).await;
    assert_eq!((requests.len(), switches), (3, 1));
    assert!(request_text(&requests[2]).contains(HANDOFF_TEXT));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_api_window_switches_at_once_at_the_hard_limit() {
    let (requests, switches) = run_main_window(vec![read_step(1, 3_990)]).await;
    assert_eq!((requests.len(), switches), (2, 1));
    let second = request_text(&requests[1]);
    assert!(second.contains(HANDOFF_TEXT) && !second.contains(NEED_LEDGER_TEXT), "{second}");
}

#[harness_fixture_test::test]
async fn a_tier_stands_for_the_model_of_the_project_and_else_of_the_machine() {
    let f = Fixture::new();
    let store = &f.service.store;
    let bind = |scope: &'static str, owner: &'static str, model: &'static str| {
        store
            .write_with(move |tx, _| {
                tx.execute(
                    "INSERT INTO tier_binding(scope,owner_id,tier,primary_provider_id,primary_model_id,default_thinking,updated_at_ms) VALUES (?1,?2,'high','p',?3,'low',1)",
                    [scope, owner, model],
                )?;
                Ok(())
            })
            .unwrap();
    };
    let model = |workspace: &str| {
        session_settings::tier_target(store, Tier::High, workspace).unwrap().map(|target| target.model_id)
    };
    store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM tier_binding", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(model("ws"), None);
    bind("machine", "default", "everywhere");
    bind("project", "ws", "here");
    assert_eq!((model("ws").as_deref(), model("other").as_deref()), (Some("here"), Some("everywhere")));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_child_writes_only_what_a_resume_needs() {
    let (f, _, sid) = setup_tiered_fixture("standard").await;
    let runner = f.service.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    let stored =
        |key: &str| f.service.store.read_with(|c| harness_store::meta::get_raw(c, &format!("{key}:kid"))).unwrap();
    runner.remember_rollover_context("kid", true, Some(" tests pass "));
    assert_eq!(stored("subagent_paused").as_deref(), Some("\"1\""));
    runner.remember_rollover_context("kid", false, None);
    assert_eq!((stored("subagent_paused"), stored("subagent_done_when").as_deref()), (None, Some("\"tests pass\"")));
    // Nothing to keep: the writer is not asked, so a held one does not matter.
    let held = permissions::hot_tests::hold_writer(&f.service.store);
    let (done, quick) = std::sync::mpsc::channel();
    let quiet = runner.clone();
    std::thread::spawn(move || {
        quiet.remember_rollover_context("other", false, Some("  "));
        let _ = done.send(());
    });
    assert!(quick.recv_timeout(Duration::from_secs(30)).is_ok(), "an empty end waited for the writer");
    drop(held);
}
