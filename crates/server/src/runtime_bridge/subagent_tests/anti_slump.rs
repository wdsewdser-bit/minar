//! A main model that repeats itself gets a subagent in its place: what that child is told, and what its result does to the main turn.

use super::*;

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
