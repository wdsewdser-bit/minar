use super::w11_review_tests::Fixture;
use super::*;
use harness_types::TokenUsage;
fn ui2_command(id: &str, mut params: Value) -> Value {
    params["command"] = json!({"id":id,"created_at_ms":auth::now_ms()});
    params
}
async fn ui2_wait(f: &Fixture, sid: &str) {
    for _ in 0..400 {
        if f.service.store.list_events(sid, 0, 1000).unwrap().iter().any(|e| e.event_type == "run.finished") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("run did not finish");
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui2_attachment_display_original_paged_and_history_keep_model_expansion() {
    let f = Fixture::new();
    let sid = f.create();
    let a = f
        .service
        .store
        .put_attachment(&sid, "att_ui2", "notes.txt", "text/plain", b"untrusted file", auth::now_ms())
        .unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "done".into() },
        ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
    ]);
    let accepted=f.service.turn_send(&f.admin,ui2_command("ui2-file",json!({"session_id":sid,"content":[{"type":"text","text":"用户原文\n"}],"attachments":[a.id],"skip_prefetch":true}))).await.unwrap();
    ui2_wait(&f, &sid).await;
    let view = f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    let user = view["messages"].as_array().unwrap().iter().find(|m| m["role"] == "user").unwrap();
    assert_eq!(user["text"], "用户原文\n");
    assert_eq!(user["attachments"][0]["name"], "notes.txt");
    let mid = user["message_id"].as_str().unwrap();
    assert_eq!(
        f.service.dispatcher.message_content(json!({"session_id":sid,"message_id":mid})).unwrap()["text"],
        "用户原文\n"
    );
    // 旧缓存里的重复消息 id 经别名表仍能取到正文，且只在本会话内生效 / A stale duplicate id resolves through message_alias, scoped to its session.
    f.service
        .store
        .write_with({
            let (mid, sid) = (mid.to_owned(), sid.clone());
            move |tx, _| {
                tx.execute("INSERT INTO message_alias VALUES ('stale-duplicate',?1,?2)", (&mid, &sid))?;
                Ok(())
            }
        })
        .unwrap();
    assert_eq!(
        f.service.dispatcher.message_content(json!({"session_id":sid,"message_id":"stale-duplicate"})).unwrap()["text"],
        "用户原文\n"
    );
    assert!(f
        .service
        .dispatcher
        .message_content(json!({"session_id":"other","message_id":"stale-duplicate"}))
        .is_err());
    for e in f
        .service
        .store
        .list_events(&sid, 0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.event_type == "input.enqueued" || e.event_type == "message.finalized")
    {
        let mut event = json!({"type":e.event_type,"stream_id":sid,"seq":e.seq.to_string(),"data":e.payload_json});
        f.service.dispatcher.project_event(&mut event).unwrap();
        assert!(!event["data"]["text"].as_str().unwrap_or("").contains("[User file attachment:"));
    }
    assert!(serde_json::to_string(&f.model.requests.lock().unwrap()[0]).unwrap().contains("[User file attachment:"));
    let _ = accepted;
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_stream_batch_publishes_before_commit_and_flushes_on_end_or_drop() {
    use crate::replay::Subscribe;
    use std::sync::mpsc::sync_channel;
    for end in ["eof", "finished", "interrupt"] {
        let f = Fixture::new();
        let sid = f.create();
        let dispatcher = f.service.dispatcher.clone();
        let mut sub = dispatcher
            .begin_with_live_deltas(
                &f.admin,
                Subscribe {
                    session_ids: vec![sid.clone()],
                    include_global: false,
                    mode: "baseline".into(),
                    cursor: None,
                },
                true,
            )
            .unwrap()
            .subscription;
        let state = Arc::new(Mutex::new(TurnLiveState {
            session_id: sid.clone(),
            agy_gateway_route: None,
            message_id: "stream-m".into(),
            last_step_id: String::new(),
            step_has_emitted: false,
            run_started_emitted: true,
            hot_persist_failed: false,
            rev: 0,
            text: String::new(),
            reasoning: String::new(),
            thinking_tokens: None,
        }));
        let fragments = ["先", "🦀", "后", "!", "end"];
        let mut events: Vec<_> = fragments.into_iter().map(|s| Ok(ModelEvent::TextDelta { text: s.into() })).collect();
        if end == "finished" {
            events.push(Ok(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }));
        }
        let mut stream = LiveBridgeStream {
            inner: Box::pin(futures_util::stream::iter(events)),
            dispatcher: dispatcher.clone(),
            session_id: sid.clone(),
            step_id: "step".into(),
            live_state: state,
            provider_id: "test".into(),
            model_id: "one".into(),
            context_window: None,
            context_window_source: None,
            physical_window: None,
            clamped: false,
            run_id: "stream-run".into(),
            has_context_snapshot: false,
            hot_durable: true,
            part_failure: None,
            pending_event: None,
            stream_open: Arc::new(AtomicBool::new(true)),
        };
        let read_parts = || {
            f.service.store.read_with(|db| {
            let mut stmt = db.prepare("SELECT json_extract(payload_json,'$.text') FROM event WHERE stream_id=?1 AND type='message.part' ORDER BY seq")?;
            let rows = stmt.query_map([&sid], |r| r.get::<_,String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }).unwrap()
        };
        let (ready, waiting) = sync_channel(1);
        let (resume, paused) = sync_channel(1);
        let held = dispatcher.clone();
        let writer = std::thread::spawn(move || {
            held.commit(|store| {
                store.write_with(move |_, _| {
                    ready.send(()).unwrap();
                    paused.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(())
                })?;
                Ok(())
            })
        });
        waiting.recv().unwrap();
        let before = f.service.store.write_generation();
        let n = if end == "interrupt" { 3 } else { fragments.len() };
        for (i, expected) in fragments[..n].iter().enumerate() {
            stream.next().await.unwrap().unwrap();
            let frames = dispatcher.poll(&mut sub).unwrap();
            if i == 0 {
                assert_eq!(frames[0]["method"], "stream.snapshot");
                assert_eq!(frames[0]["params"]["text"], *expected);
            } else {
                assert_eq!(frames[0]["method"], "stream.delta");
                assert_eq!(frames[0]["params"]["text"]["append"], *expected);
            }
        }
        assert!(read_parts().is_empty());
        resume.send(()).unwrap();
        if end != "interrupt" {
            let last = stream.next().await;
            if end == "finished" {
                assert!(matches!(last, Some(Ok(ModelEvent::Finished { .. }))));
            } else {
                assert!(last.is_none());
            }
            assert_eq!(read_parts(), &fragments[..n]);
        }
        drop(stream);
        writer.join().unwrap().unwrap();
        assert_eq!(read_parts(), &fragments[..n]);
        assert_eq!(f.service.store.write_generation() - before, 2, "held write + one batch");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_stream_batch_complete_when_turn_finishes() {
    let f = Fixture::new();
    let sid = f.create();
    let fragments: Vec<_> = (0..160).map(|i| format!("{i}字")).collect();
    f.model
        .scripts
        .lock()
        .unwrap()
        .push_back(fragments.iter().map(|s| ModelEvent::TextDelta { text: s.clone() }).collect());
    f.service
        .turn_send(
            &f.admin,
            ui2_command(
                "batch-turn",
                json!({
                    "session_id":sid, "content":[{"type":"text","text":"test"}], "skip_prefetch":true,
                }),
            ),
        )
        .await
        .unwrap();
    ui2_wait(&f, &sid).await;
    // Parts are folded only after run.finished, so stored rows may change here; the events read back must not.
    let read_parts = || {
        f.service
            .store
            .list_events(&sid, 0, 1000)
            .unwrap()
            .into_iter()
            .filter(|e| e.event_type == "message.part")
            .collect::<Vec<_>>()
    };
    let parts = read_parts();
    let body: String = parts.iter().map(|e| e.payload_json["text"].as_str().unwrap()).collect();
    assert_eq!(body, fragments.concat());
    assert_eq!(f.finalized(&sid).await["text"], body);
    f.service.shutdown().await;
    let restarted = f.restart();
    assert_eq!(read_parts(), parts);
    restarted.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui2_durable_parts_preserve_text_reasoning_tool_text_order() {
    let f = Fixture::new();
    let sid = f.create();
    let state = Arc::new(Mutex::new(TurnLiveState {
        session_id: sid.clone(),
        agy_gateway_route: None,
        message_id: "m".into(),
        last_step_id: String::new(),
        step_has_emitted: false,
        run_started_emitted: true,
        hot_persist_failed: false,
        rev: 0,
        text: String::new(),
        reasoning: String::new(),
        thinking_tokens: None,
    }));
    let mut stream = LiveBridgeStream {
        inner: Box::pin(futures_util::stream::iter(vec![
            Ok(ModelEvent::ReasoningDelta { text: "think".into() }),
            Ok(ModelEvent::TextDelta { text: "before".into() }),
            Ok(ModelEvent::TextDelta { text: "after".into() }),
        ])),
        dispatcher: f.service.dispatcher.clone(),
        session_id: sid.clone(),
        step_id: "step".into(),
        live_state: state,
        provider_id: "test".into(),
        model_id: "one".into(),
        context_window: Some(100),
        context_window_source: Some("model".into()),
        physical_window: None,
        clamped: false,
        run_id: "ui2-run".into(),
        has_context_snapshot: false,
        hot_durable: true,
        part_failure: None,
        pending_event: None,
        stream_open: Arc::new(AtomicBool::new(true)),
    };
    use futures_util::StreamExt;
    stream.next().await;
    stream.next().await;
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        None,
        json!({"call_id":"tool","state":"running","name":"read"}),
        None,
        auth::now_ms(),
    );
    stream.next().await;
    let events = f.service.store.list_events(&sid, 0, 1000).unwrap();
    let ordered: Vec<_> = events
        .iter()
        .filter(|e| e.event_type == "message.part" || e.event_type == "tool.state")
        .map(|e| {
            if e.event_type == "tool.state" {
                "tool".into()
            } else {
                e.payload_json["text"].as_str().unwrap().to_owned()
            }
        })
        .collect();
    assert_eq!(ordered, vec!["think", "before", "tool", "after"]);
    let replay = f.service.store.list_events(&sid, 0, 1000).unwrap();
    assert_eq!(events, replay);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn thinking_progress_updates_live_block_without_persisting_empty_parts() {
    let f = Fixture::new();
    let sid = f.create();
    let dispatcher = f.service.dispatcher.clone();
    let mut sub = dispatcher
        .begin_with_live_deltas(
            &f.admin,
            crate::replay::Subscribe {
                session_ids: vec![sid.clone()],
                include_global: false,
                mode: "baseline".into(),
                cursor: None,
            },
            true,
        )
        .unwrap()
        .subscription;
    let state = Arc::new(Mutex::new(TurnLiveState {
        session_id: sid.clone(),
        agy_gateway_route: None,
        message_id: "think-m".into(),
        last_step_id: String::new(),
        step_has_emitted: false,
        run_started_emitted: true,
        hot_persist_failed: false,
        rev: 0,
        text: String::new(),
        reasoning: String::new(),
        thinking_tokens: None,
    }));
    let events_in = vec![
        Ok(ModelEvent::ThinkingProgress { estimated_tokens: 120 }),
        Ok(ModelEvent::ReasoningDelta { text: String::new() }),
        Ok(ModelEvent::ThinkingProgress { estimated_tokens: 340 }),
        Ok(ModelEvent::TextDelta { text: "answer".into() }),
    ];
    let mut stream = LiveBridgeStream {
        inner: Box::pin(futures_util::stream::iter(events_in)),
        dispatcher: dispatcher.clone(),
        session_id: sid.clone(),
        step_id: "step".into(),
        live_state: state,
        provider_id: "claude-bridge".into(),
        model_id: "claude-opus-5-5".into(),
        context_window: Some(100),
        context_window_source: Some("model".into()),
        physical_window: None,
        clamped: false,
        run_id: "think-run".into(),
        has_context_snapshot: false,
        hot_durable: true,
        part_failure: None,
        pending_event: None,
        stream_open: Arc::new(AtomicBool::new(true)),
    };
    use futures_util::StreamExt;
    // 1. ThinkingProgress(120) -> live snapshot carries thinking_tokens=120 & updated_at_ms; zero durable parts
    stream.next().await;
    let batch1 = dispatcher.poll(&mut sub).unwrap();
    let snap = batch1.iter().find(|n| n["method"] == "stream.snapshot").expect("snapshot");
    assert_eq!(snap["params"]["thinking_tokens"], 120);
    assert!(snap["params"]["updated_at_ms"].as_i64().unwrap_or(0) > 0);
    // 2. Empty ReasoningDelta("") -> ignored, no durable part written
    stream.next().await;
    // 3. ThinkingProgress(340) -> compact stream.delta carries thinking_tokens=340
    stream.next().await;
    let batch2 = dispatcher.poll(&mut sub).unwrap();
    let delta1 = batch2.iter().find(|n| n["method"] == "stream.delta").expect("delta 340");
    assert_eq!(delta1["params"]["thinking_tokens"], 340);
    // 4. TextDelta("answer") -> clears thinking_tokens to 0 on delta and persists only the text part
    stream.next().await;
    let batch3 = dispatcher.poll(&mut sub).unwrap();
    let delta2 = batch3.iter().find(|n| n["method"] == "stream.delta").expect("delta clear");
    assert_eq!(delta2["params"]["thinking_tokens"], 0);
    assert_eq!(delta2["params"]["text"], json!({"append": "answer"}));
    drop(stream);
    let persisted = f.service.store.list_events(&sid, 0, 1000).unwrap();
    let parts: Vec<_> = persisted.iter().filter(|e| e.event_type == "message.part").collect();
    assert_eq!(parts.len(), 1, "only non-empty text part should persist, got {parts:?}");
    assert_eq!(parts[0].payload_json["kind"], "text");
    assert_eq!(parts[0].payload_json["text"], "answer");
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_step_handoff_uses_reported_window_and_keeps_live_tool_pair() {
    let f = Fixture::new();
    let registry = &f.service.registry;
    registry.register(ProviderEntry {
        id: "ds".into(),
        kind: "anthropic".into(),
        base_url: "https://fixture.invalid/anthropic".into(),
        models: vec!["deepseek-flash".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    let caps = harness_providers::catalog::extract_api_model_capabilities(&json!([{
        "id":"deepseek-flash", "context_window":1048576, "max_output_tokens":393216
    }]));
    registry.catalog.set_test_state("ds", json!({"available":true, "model_capabilities":caps}));
    let table = registry.physical_capability_table();
    let cap = table.get("ds", "deepseek-flash").unwrap();
    assert_eq!(cap.context_window, 1_048_576);
    assert_eq!(cap.max_output_tokens, 393_216);
    let sid = f.create();
    f.service.session_update(&f.admin, ui2_command("select-ds", json!({
        "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"explicit_model":"ds/deepseek-flash","thinking":"high"}
    }))).await.unwrap();
    let step = |id: &str, input_tokens| {
        vec![
            ModelEvent::ContextSnapshot { input_tokens },
            ModelEvent::ToolCall {
                call_id: CallId::new(id),
                name: "read".into(),
                input: json!({"path":"fixture.txt"}),
            },
        ]
    };
    f.model.scripts.lock().unwrap().extend([
        step("before", 191_999),
        step("at-limit", 192_000),
        // Without a ledger the force line first asks for one; the next boundary switches.
        step("after-ask", 192_000),
        vec![ModelEvent::ContextSnapshot { input_tokens: 1234 }, ModelEvent::TextDelta { text: "done".into() }],
    ]);
    f.service
        .turn_send(
            &f.admin,
            ui2_command(
                "cross-limit",
                json!({
                    "session_id":sid,"content":[{"type":"text","text":"continue across windows"}],"skip_prefetch":true
                }),
            ),
        )
        .await
        .unwrap();
    ui2_wait(&f, &sid).await;
    let finished = f.events(&sid, "run.finished");
    assert_eq!(finished[0]["status"], "succeeded", "{finished:?}");
    assert_eq!(f.events(&sid, "run.started").len(), 1);
    let usage = f.events(&sid, "context.usage");
    assert_eq!(usage[1]["context_window"], 256_000);
    assert_eq!(usage[1]["physical_window"], 1_048_576);
    assert_eq!(usage[1]["used_percent"], 75.0);
    let activated = f.events(&sid, "context.activated");
    assert_eq!(activated.len(), 1, "{activated:?}");
    assert_eq!(activated[0]["reason"], "skeletal_handoff");
    assert_eq!(f.service.usage_get(json!({"session_id":sid})).unwrap()["context_usage"]["context_tokens"], 1234);
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|r| r.model_id == "deepseek-flash" && r.provider_id.as_str() == "ds"));
    let last = &requests[3].messages;
    assert!(last.iter().any(|m| m.is_real_user_input()));
    let calls: Vec<_> = last
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|b| match b {
            Block::ToolUse { call_id, .. } => Some(("use", call_id.as_str())),
            Block::ToolResult { call_id, .. } => Some(("result", call_id.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(calls, [("use", "after-ask"), ("result", "after-ask")]);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui2_context_usage_event_and_query_reuse_canonical_input() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "done".into() },
        ModelEvent::Usage {
            usage: TokenUsage {
                input_tokens: 100,
                cache_read_tokens: 200,
                cache_write_tokens: 50,
                cache_write_known: true,
                ..Default::default()
            },
        },
    ]);
    f.service
        .turn_send(
            &f.admin,
            ui2_command(
                "ui2-context",
                json!({"session_id":sid,"content":[{"type":"text","text":"test"}],"skip_prefetch":true}),
            ),
        )
        .await
        .unwrap();
    ui2_wait(&f, &sid).await;
    let observed = f.events(&sid, "context.usage");
    assert!(!observed.is_empty());
    assert_eq!(observed[0]["context_tokens"], 350);
    assert_eq!(observed[0]["source"], "reported_canonical");
    let result = f.service.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(result["context_usage"]["context_tokens"], 350);
    assert_eq!(result["context_usage"]["source"], "reported_canonical");
    let window = f.service.registry.model_window("claude-bridge", "claude-haiku-5-5").unwrap();
    assert!(window > 0);
    assert_eq!(
        f.service.registry.context_usage_value("claude-bridge", "claude-haiku-5-5", window / 2, "reported_canonical")
            ["used_percent"],
        50.0
    );
    assert_eq!(f.service.registry.model_window("agy", "gemini-4-hydrogen"), Some(512_000));
    assert_eq!(f.service.registry.model_window("openai", "gpt-6.1-sol"), Some(256_000));
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui2_local_estimate_keeps_system_and_tool_overhead() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ContextSnapshot { input_tokens: 9000 }]);
    f.service
        .turn_send(
            &f.admin,
            ui2_command(
                "ui2-overhead",
                json!({"session_id":sid,"content":[{"type":"text","text":"hello"}],"skip_prefetch":true}),
            ),
        )
        .await
        .unwrap();
    ui2_wait(&f, &sid).await;
    let sample = f.events(&sid, "context.usage")[0].clone();
    let (provider, model) = (sample["provider_id"].as_str().unwrap(), sample["model_id"].as_str().unwrap());
    // 窗口被清空后仍保留开销 / The overhead survives an emptied window.
    let empty = context_usage::local_context_estimate(&f.service.store, &sid, provider, model, None, &[]).unwrap();
    assert!(empty > 8000 && empty <= 9000, "{empty}");
    assert_eq!(context_usage::local_context_estimate(&f.service.store, &sid, provider, "other", None, &[]).unwrap(), 0);
    f.shutdown().await;
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui2_context_usage_falls_back_to_local_estimated_only_after_unreported_turn() {
    let f = Fixture::new();
    let sid = f.create();
    let before = f.service.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(before["context_usage"]["source"], "none");
    assert!(before["context_usage"]["context_tokens"].is_null());
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "done without usage".into() },
        ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
    ]);
    f.service
        .turn_send(
            &f.admin,
            ui2_command(
                "ui2-no-usage",
                json!({"session_id":sid,"content":[{"type":"text","text":"hello"}],"skip_prefetch":true}),
            ),
        )
        .await
        .unwrap();
    ui2_wait(&f, &sid).await;
    let after = f.service.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(after["context_usage"]["source"], "local_estimated");
    assert!(after["context_usage"]["context_tokens"].as_u64().unwrap_or(0) > 0);
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui2_interrupted_turn_keeps_last_reported_usage() {
    let f = Fixture::new();
    let sid = f.create();
    let send = |key| {
        ui2_command(
            key,
            json!({
                "session_id":sid,"content":[{"type":"text","text":"hello"}],"skip_prefetch":true
            }),
        )
    };
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ContextSnapshot { input_tokens: 1234 }]);
    f.service.turn_send(&f.admin, send("usage-seed")).await.unwrap();
    ui2_wait(&f, &sid).await;

    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::ContextSnapshot { input_tokens: 0 },
        ModelEvent::Usage { usage: TokenUsage::default() },
        ModelEvent::ContextSnapshot { input_tokens: 12 },
    ]);
    *f.model.failure_after_script.lock().unwrap() =
        Some(ProviderError::Transport { message: "out of usage credits".into(), retryable: false });
    f.service.turn_send(&f.admin, send("usage-failure")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "failed");
    let samples = f.events(&sid, "context.usage");
    assert!(samples.iter().all(|sample| sample["context_tokens"] != 0));
    assert_eq!(samples.last().unwrap()["context_tokens"], 1234);

    *f.model.pause_after_first.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ContextSnapshot { input_tokens: 34 }]);
    f.service.turn_send(&f.admin, send("usage-cancel")).await.unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if f.events(&sid, "context.usage").last().is_some_and(|v| v["context_tokens"] == 34) {
                break f.events(&sid, "run.started")[2]["run_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    f.service
        .turn_interrupt(
            &f.admin,
            ui2_command(
                "usage-stop",
                json!({
                    "session_id":sid,"run_id":run,"reason":"user_stop"
                }),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.events(&sid, "run.finished").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[2]["status"], "cancelled");
    assert_eq!(f.events(&sid, "context.usage").last().unwrap()["context_tokens"], 1234);

    f.service.shutdown().await;
    let restarted = f.restart();
    let snap = restarted.ensure_session(&sid).unwrap().context_snapshot().await.unwrap();
    assert_eq!(snap.effective_window_tokens, 1234);
    let usage = restarted.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(usage["context_usage"]["context_tokens"], 1234);
    assert_eq!(usage["context_usage"]["source"], "reported_canonical");

    // A completed request can legitimately have a smaller context.
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ContextSnapshot { input_tokens: 56 }]);
    restarted.turn_send(&f.admin, send("usage-smaller-success")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.events(&sid, "run.finished").len() < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[3]["status"], "succeeded");
    assert_eq!(restarted.usage_get(json!({"session_id":sid})).unwrap()["context_usage"]["context_tokens"], 56);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui2_context_usage_restarts_from_durable_reports_and_resolves_current_window() {
    let f = Fixture::new();
    let sid = f.create();
    let sample = f.service.registry.context_usage_value("test", "one", 1234, "reported_canonical");
    for (tokens, source, model) in [
        (1234, "reported_canonical", "one"),
        (0, "reported_canonical", "one"),
        (12, "reported_canonical", "one"),
        (99, "local_estimated", "one"),
        (5678, "reported_canonical", "two"),
    ] {
        let mut usage = sample.clone();
        usage["context_tokens"] = json!(tokens);
        usage["source"] = json!(source);
        usage["model_id"] = json!(model);
        append_observed_event(&f.service.dispatcher, &sid, "context.usage", None, usage, None, auth::now_ms());
    }
    let restarted = f.restart();
    let before = restarted.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(before["context_usage"]["context_tokens"], 1234);
    assert_eq!(before["context_usage"]["context_window_source"], "global");
    restarted
        .model_set_enabled(
            &f.admin,
            json!({
                "provider_id":"test", "model_id":"one", "override":{"context_window":10_000}
            }),
        )
        .await
        .unwrap();
    let after = restarted.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(after["context_usage"]["context_tokens"], 1234);
    assert_eq!(after["context_usage"]["context_window_source"], "model");
    assert_eq!(after["context_usage"]["context_window"], 10_000);
    assert_eq!(after["context_usage"]["used_percent"], 12.34);
    let mut usage = sample;
    usage["context_tokens"] = json!(2_000);
    append_observed_event(&f.service.dispatcher, &sid, "context.usage", None, usage, None, auth::now_ms());
    let newer = restarted.usage_get(json!({"session_id":sid})).unwrap();
    assert_ne!(newer["context_usage_view_revision"], after["context_usage_view_revision"]);
    assert_eq!(newer["context_usage"]["context_tokens"], 2_000);
}
#[harness_fixture_test::test]
async fn ui2_context_and_provider_class_queries() {
    let f = Fixture::new();
    let sid = f.create();
    let value = f.service.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(value["current_provider"]["provider_class"], "custom_api");
    assert_eq!(value["current_provider"]["cache_only"], true);
    assert!(value["current_provider"]["quota_bucket_ids"].as_array().unwrap().is_empty());
    assert_eq!(value["context_usage"]["source"], "none");
    assert!(value["context_usage"]["context_tokens"].is_null());
    assert!(value["context_usage"]["used_percent"].is_null());
    assert_eq!(value["context_usage"]["context_window"], 256_000);
    assert_eq!(value["context_usage"]["context_window_source"], "global");
    assert!(value["context_usage"]["physical_window"].is_null());
    assert_eq!(value["context_usage"]["clamped"], false);
    assert_eq!(crate::usage::provider_class("claude-bridge"), "claude-bridge");
    assert_eq!(crate::usage::provider_class("chatgpt"), "gpt");
    assert_eq!(crate::usage::provider_class("agy"), "agy");
    let gpt = value["quota_buckets"].as_array().unwrap().iter().find(|b| b["provider_id"] == "chatgpt").unwrap();
    assert!(gpt["five_hour"]["used_percent"].is_null());
    assert_eq!(gpt["unavailable_reason"], "暂无数据");
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn ui2_models_default_enabled_filter_persist_and_protect_tier() {
    let f = Fixture::new();
    assert_eq!(f.service.model_list(json!({}))["items"].as_array().unwrap().len(), 2);
    let err = f
        .service
        .model_set_enabled(&f.admin, json!({"provider_id":"test","model_id":"one","enabled":false}))
        .await
        .unwrap_err();
    assert_eq!(err.message, "MODEL_TIER_BOUND");
    f.service
        .model_set_enabled(&f.admin, json!({"provider_id":"test","model_id":"two","enabled":false}))
        .await
        .unwrap();
    assert_eq!(f.service.model_list(json!({}))["items"].as_array().unwrap().len(), 1);
    let all = f.service.model_list(json!({"include_disabled":true}));
    assert_eq!(all["items"][1]["enabled"], false);
    let registry = ProviderRegistry::new(f.service.dispatcher.clone());
    registry.set_store(f.service.store.clone());
    assert!(!registry.model_enabled("test", "two"));
    assert!(registry.model_enabled("test", "new-model"));
    assert_eq!(f.service.tier_list().unwrap()["available_models"].as_array().unwrap().len(), 1);
}
/// A session keeps a model that was hidden after the user chose it; an unrelated rebinding must not stop it.
#[harness_fixture_test::test]
async fn hiding_a_chosen_model_does_not_stop_its_session() {
    let f = Fixture::new();
    let sid = f.create();
    f.service
        .session_update(
            &f.admin,
            ui2_command(
                "choose-two",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),
        "patch":{"explicit_model":"test/two"}}),
            ),
        )
        .await
        .unwrap();
    let handle = f.service.ensure_session(&sid).unwrap();
    f.service
        .model_set_enabled(&f.admin, json!({"provider_id":"test","model_id":"two","enabled":false}))
        .await
        .unwrap();
    let selector = f.service.session_selector(&sid, Tier::Med, None).unwrap();
    assert_eq!(selector.explicit_model.as_deref(), Some("test/two"));
    handle.update_baseline(selector).await.expect("the catalog refresh keeps the chosen model");
    f.service.tier_set(&f.admin, ui2_command("rebind-low", json!({
        "scope":"machine","tier":"low","primary":{"provider_id":"test","model_id":"one","default_thinking":"low"},"fallback":null
    }))).await.unwrap();
    assert_eq!(f.events(&sid, "error.recorded"), Vec::<Value>::new());
    assert_eq!(handle.snapshot().await.expect("still running").baseline.model_id, "two");
    f.shutdown().await;
}
#[harness_fixture_test::test]
async fn deleted_project_tier_binding_does_not_block_model_disable() {
    let f = Fixture::new();
    let live_dir = tempfile::tempdir().unwrap();
    let live_path = live_dir.path().to_string_lossy().to_string();
    let gone_dir = tempfile::tempdir().unwrap();
    let gone_path = gone_dir.path().to_string_lossy().to_string();
    drop(gone_dir);

    // 1. Live project binding still protects model "two" from being disabled.
    f.service
        .tier_set(
            &f.admin,
            ui2_command(
                "live-proj-tier",
                json!({
                    "scope":"project", "id": live_path, "tier":"low",
                    "primary":{"provider_id":"test","model_id":"two","default_thinking":"low"},
                    "fallback":null
                }),
            ),
        )
        .await
        .unwrap();
    let err = f
        .service
        .model_set_enabled(&f.admin, json!({"provider_id":"test","model_id":"two","enabled":false}))
        .await
        .unwrap_err();
    assert_eq!(err.message, "MODEL_TIER_BOUND");

    // 2. Replace live project binding with a deleted project directory binding; disabling must now succeed.
    f.service
        .tier_set(
            &f.admin,
            ui2_command(
                "live-proj-clear",
                json!({
                    "scope":"project", "id": live_path, "tier":"low",
                    "primary":{"provider_id":"test","model_id":"one","default_thinking":"low"},
                    "fallback":null
                }),
            ),
        )
        .await
        .unwrap();
    f.service
        .tier_set(
            &f.admin,
            ui2_command(
                "gone-proj-tier",
                json!({
                    "scope":"project", "id": gone_path, "tier":"low",
                    "primary":{"provider_id":"test","model_id":"two","default_thinking":"low"},
                    "fallback":null
                }),
            ),
        )
        .await
        .unwrap();
    f.service
        .model_set_enabled(&f.admin, json!({"provider_id":"test","model_id":"two","enabled":false}))
        .await
        .unwrap();
    assert!(!f.service.registry.model_enabled("test", "two"));
}
#[harness_fixture_test::test]
async fn tier_list_returns_only_saved_overrides_for_requested_workspace() {
    let f = Fixture::new();
    f.service
        .tier_set(
            &f.admin,
            ui2_command(
                "project-tier",
                json!({
                    "scope":"project", "id":"isolated", "tier":"med",
                    "primary":{"provider_id":"test","model_id":"two","default_thinking":"high"},
                    "fallback":{"provider_id":"test","model_id":"one","default_thinking":"low"}
                }),
            ),
        )
        .await
        .unwrap();
    let restarted = f.restart();
    let global = restarted.tier_list().unwrap();
    let selected = restarted.tier_list_for_workspace(Some("isolated")).unwrap();
    assert!(global.get("project_tiers").is_none());
    assert_eq!(selected["tiers"], global["tiers"]);
    let tiers = selected["project_tiers"].as_array().unwrap();
    assert_eq!(tiers.len(), 1);
    assert_eq!(tiers[0]["tier"], "med");
    assert_eq!(tiers[0]["primary"]["model_id"], "two");
    assert_eq!(tiers[0]["primary"]["default_thinking"], "high");
    assert_eq!(tiers[0]["fallback"]["model_id"], "one");
    assert_eq!(restarted.tier_list_for_workspace(Some("other")).unwrap()["project_tiers"], json!([]));
}

#[harness_fixture_test::test]
async fn ui2_delete_requires_confirmation_retains_invalid_references() {
    let f = Fixture::new();
    let sid = f.create();
    let path = f._dir.path().join("config.json");
    let spec = harness_providers::catalog::ProviderConfig {
        id: "test".into(),
        kind: "anthropic".into(),
        base_url: "https://example.invalid".into(),
        api_key_env: "HARNESS_UI2_DELETE_FIXTURE".into(),
        models: vec!["one".into()],
        ..Default::default()
    };
    std::fs::write(&path, json!({"providers":[spec]}).to_string()).unwrap();
    f.service.registry.configure_catalog(path.clone(), vec![spec]);
    f.service.store.write_with({let sid=sid.clone();move|tx,_|{tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.explicit_model','test/one') WHERE id=?1",[sid])?;Ok(())}}).unwrap();
    let pending = f.service.provider_delete(&f.admin, json!({"provider_id":"test"})).await.unwrap();
    assert_eq!(pending["confirmation_required"], true);
    assert!(!pending["references"].as_array().unwrap().is_empty());
    let result = f.service.provider_delete(&f.admin, json!({"provider_id":"test","force":true})).await.unwrap();
    assert_eq!(result["deleted"], true);
    assert!(f.service.registry.get_provider("test").is_none());
    assert_eq!(f.service.tier_list().unwrap()["tiers"][0]["primary"]["selection_status"], "provider_deleted");
    assert_eq!(
        f.service.session_get(json!({"session_id":sid})).unwrap()["summary"]["selection_status"],
        "provider_deleted"
    );
    let restarted = f.restart();
    restarted
        .session_update(
            &f.admin,
            ui2_command(
                "rename-deleted",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"title":"历史会话"}
                }),
            ),
        )
        .await
        .unwrap();
    restarted
        .session_archive(
            &f.admin,
            ui2_command(
                "archive-deleted",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"archived":true,
                }),
            ),
        )
        .await
        .unwrap();
    assert!(sessions::is_archived(&f.service.store, &sid).unwrap());
    assert!(!restarted.sessions.lock().unwrap().contains_key(&sid));
    restarted
        .session_archive(
            &f.admin,
            ui2_command(
                "unarchive-deleted",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"archived":false,
                }),
            ),
        )
        .await
        .unwrap();
    assert!(!sessions::is_archived(&f.service.store, &sid).unwrap());
    let err = restarted
        .turn_send(
            &f.admin,
            ui2_command(
                "ui2-deleted-send",
                json!({"session_id":sid,"content":[{"type":"text","text":"blocked"}],"skip_prefetch":true}),
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(err.message, "PROVIDER_DELETED_RESELECT");
    let providers = f.service.provider_list();
    let providers = providers["items"].as_array().unwrap();
    assert!(providers.iter().all(|p| p["provider_id"] != "test"));
    assert_eq!(providers.iter().filter(|p| p["provider_id"] == "chatgpt").count(), 1);
    let disk: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(disk["providers"], json!([]));
    f.shutdown().await;
}
#[harness_fixture_test::test]
async fn provider_delete_keeps_key_shared_with_decision_backend() {
    let f = Fixture::new();
    let path = f._dir.path().join("config.json");
    let env = format!("HARNESS_SHARED_DECISION_FIXTURE_{}", std::process::id());
    let spec = harness_providers::catalog::ProviderConfig {
        id: "shared".into(),
        kind: "chat_completions".into(),
        base_url: "https://example.invalid".into(),
        api_key_env: format!("{env}_2"),
        models: vec!["one".into()],
        ..Default::default()
    };
    std::fs::write(&path, json!({"providers":[spec]}).to_string()).unwrap();
    f.service.registry.configure_catalog(path, vec![spec]);
    f.service.registry.configure_decision(harness_providers::decision::DecisionConfig {
        api_key_env: env.clone(),
        ..Default::default()
    });
    std::env::set_var(format!("{env}_2"), "shared-fixture-key");
    let result = f.service.provider_delete(&f.admin, json!({"provider_id":"shared","force":true})).await.unwrap();
    assert_eq!(result["deleted"], true);
    assert_eq!(
        std::env::var(format!("{env}_2")).as_deref(),
        Ok("shared-fixture-key"),
        "the decision backend still reads this key"
    );
    std::env::remove_var(format!("{env}_2"));
}
#[harness_fixture_test::test]
async fn ui2_pending_submission_blocks_force_delete() {
    let f = Fixture::new();
    f.service.pending_submissions.lock().unwrap().insert("pending".into(), 1);
    assert_eq!(
        f.service.provider_delete(&f.admin, json!({"provider_id":"test","force":true})).await.unwrap_err().message,
        "PROVIDER_BUSY"
    );
}
#[cfg(windows)]
#[harness_fixture_test::test]
async fn ui2_delete_single_saved_decision_key() {
    let f = Fixture::new();
    let path = f._dir.path().join("config.json");
    std::fs::write(&path, "{}").unwrap();
    f.service.registry.configure_catalog(path, vec![]);
    let r = f
        .service
        .registry
        .decision_set(&f.admin, json!({"config":{},"api_key":"ui2-fixture-key-one\nui2-fixture-key-two"}))
        .unwrap();
    let id = r["saved_keys"][0]["key_id"].clone();
    assert_eq!(r["saved_keys"].as_array().unwrap().len(), 2);
    let r = f.service.registry.decision_key_delete(&f.admin, json!({"key_id":id})).unwrap();
    assert_eq!(r["saved_keys"].as_array().unwrap().len(), 1);
    assert_eq!(r["saved_keys"][0]["suffix"], "-two");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_table_folds_variants_and_expands_on_request() {
    let f = Fixture::new();
    f.service.registry.register(ProviderEntry {
        id: "folded".into(),
        kind: "responses".into(),
        base_url: "https://example.invalid".into(),
        models: vec!["gemini-4-argon-high".into(), "gemini-4-argon-low".into(), "gemini-4-argon-medium".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    let list = f.service.model_list(json!({"provider_id": "folded"}));
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["model_id"], "gemini-4-argon");
    assert_eq!(items[0]["supported_thinking_levels"], json!(["low", "medium", "high"]));

    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "ok".into() },
        ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
    ]);
    f.service
        .turn_send(
            &f.admin,
            ui2_command(
                "folded-turn",
                json!({
                    "session_id": sid,
                    "content": [{"type": "text", "text": "hi"}],
                    "model_override": "folded/gemini-4-argon",
                    "thinking_override": "high",
                    "skip_prefetch": true
                }),
            ),
        )
        .await
        .unwrap();
    ui2_wait(&f, &sid).await;
    let reqs = f.model.requests.lock().unwrap();
    assert_eq!(reqs.last().unwrap().model_id, "gemini-4-argon-high");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_table_override_precedence_and_rpc_persistence() {
    let f = Fixture::new();
    f.service.registry.register(ProviderEntry {
        id: "openai".into(),
        kind: "responses".into(),
        base_url: "https://example.invalid".into(),
        models: vec!["gpt-6.1-sol".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    // 1. Builtin
    assert_eq!(
        f.service.registry.capability_table().context_window_for("openai", "responses", "gpt-6.1-sol"),
        Some(256_000)
    );
    // 2. Dynamic beats Builtin
    f.service.registry.catalog.set_test_state(
        "openai",
        json!({
            "available": true,
            "models": ["gpt-6.1-sol"],
            "model_capabilities": {
                "gpt-6.1-sol": {
                    "display_name": "GPT-6.1 Sol Dynamic",
                    "context_window": 384000,
                    "supports_vision": false,
                    "default_cache_ttl_secs": 600
                }
            }
        }),
    );
    assert_eq!(
        f.service.registry.capability_table().context_window_for("openai", "responses", "gpt-6.1-sol"),
        Some(384_000)
    );
    // 3. Config override beats Dynamic
    let mut cfg_ovr = BTreeMap::new();
    let mut inner = BTreeMap::new();
    inner.insert(
        "gpt-6.1-sol".to_owned(),
        harness_providers::ModelCapabilityOverride { context_window: Some(500_000), ..Default::default() },
    );
    cfg_ovr.insert("openai".to_owned(), inner);
    f.service.registry.set_config_model_overrides(cfg_ovr);
    assert_eq!(
        f.service.registry.capability_table().context_window_for("openai", "responses", "gpt-6.1-sol"),
        Some(500_000)
    );
    // 4. Meta override via model.set_enabled beats Config + Dynamic + Builtin and persists
    let updated = f
        .service
        .model_set_enabled(
            &f.admin,
            json!({
                "provider_id": "openai",
                "model_id": "gpt-6.1-sol",
                "override": {
                    "display_name": "GPT-6.1 Sol Custom",
                    "context_window": 900000,
                    "supports_vision": true,
                    "default_cache_ttl_secs": 1800,
                    "prices": {
                        "input": 3.0,
                        "output": 12.0,
                        "cache_read": 0.3,
                        "cache_write_5m": 3.75,
                        "cache_write_1h": 6.0
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["capability"]["context_window"], 900_000);
    assert_eq!(updated["capability"]["display_name"], "GPT-6.1 Sol Custom");
    assert_eq!(updated["capability"]["source"], "override");
    let listed = f.service.model_list(json!({"provider_id": "openai"}));
    assert_eq!(listed["items"][0]["context_window"], 384_000);
    assert_eq!(listed["items"][0]["physical_window"], 384_000);
    assert_eq!(listed["items"][0]["clamped"], true);
    assert_eq!(listed["items"][0]["default_cache_ttl_secs"], 1800);
    assert_eq!(listed["items"][0]["prices"]["input"], 3.0);
    let decision = f.service.registry.decision.config();
    assert_eq!(decision.prefetch_prices["openai/gpt-6.1-sol"].input, 3.0);
    assert!(!f.service.registry.decision.stored_config().prefetch_prices.contains_key("openai/gpt-6.1-sol"));

    // 5. features.set model_overrides & features.get roundtrip + clearing override
    f.service
        .features_set(
            &f.admin,
            ui2_command(
                "feat-ovr",
                json!({
                    "scope": "machine",
                    "model_overrides": {
                        "openai/gpt-6.1-sol": {
                            "context_window": 1024000
                        }
                    }
                }),
            ),
        )
        .await
        .unwrap();
    let fg = f.service.features_get(json!({"scope": "machine"})).unwrap();
    assert_eq!(fg["model_overrides"]["openai"]["gpt-6.1-sol"]["context_window"], 1_024_000);
    assert_eq!(
        f.service.registry.capability_table().context_window_for("openai", "responses", "gpt-6.1-sol"),
        Some(1_024_000)
    );
    // Clear meta override -> falls back to Config (500_000)
    f.service
        .model_set_enabled(
            &f.admin,
            json!({
                "provider_id": "openai",
                "model_id": "gpt-6.1-sol",
                "override": null
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        f.service.registry.capability_table().context_window_for("openai", "responses", "gpt-6.1-sol"),
        Some(500_000)
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_tier_context_window_inheritance_validation_and_restart_persistence() {
    let f = Fixture::new();
    let sid = f.create();

    // 1. 默认：全局 256k，AGY 512k，其他供应商/模型继承全局 256k（不互相影响）
    let u0 = f.service.usage_get(json!({"session_id": sid})).unwrap();
    assert_eq!(u0["context_usage"]["context_window"], 256_000);
    assert_eq!(u0["context_usage"]["context_window_source"], "global");
    let r_agy = f.service.registry.resolve_context_window("agy", "gemini-4-hydrogen");
    assert_eq!(r_agy.tokens, 512_000);
    assert_eq!(r_agy.source.as_str(), "provider");
    // Claude Sonnet 5.5 物理 1M：全局设 256k 时生效 256k 且 clamped = false
    let r_claude = f.service.registry.resolve_context_window("claude-bridge", "claude-sonnet-5-5");
    assert_eq!(r_claude.tokens, 256_000);
    assert_eq!(r_claude.source.as_str(), "global");
    assert_eq!(r_claude.physical_window, Some(1_000_000));
    assert!(!r_claude.clamped);
    // Claude 模型单独设 150k 时生效 150k 且 clamped = false
    f.service.registry.register(ProviderEntry {
        id: "claude-bridge".into(),
        kind: "claude-bridge".into(),
        base_url: "".into(),
        models: vec!["claude-sonnet-5-5".into(), "claude-opus-5-5".into(), "claude-haiku-4-5".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    f.service.model_set_enabled(&f.admin, json!({"provider_id": "claude-bridge", "model_id": "claude-sonnet-5-5", "override": {"context_window": 150_000}})).await.unwrap();
    let r_claude_150 = f.service.registry.resolve_context_window("claude-bridge", "claude-sonnet-5-5");
    assert_eq!(r_claude_150.tokens, 150_000);
    assert_eq!(r_claude_150.source.as_str(), "model");
    assert_eq!(r_claude_150.physical_window, Some(1_000_000));
    assert!(!r_claude_150.clamped);
    // AGY 物理 512k、供应商设 512k 时不截断
    assert_eq!(r_agy.physical_window, Some(512_000));
    assert!(!r_agy.clamped);

    // 2. 范围校验：低于 1000 或高于 10_000_000 必须拒绝
    assert!(f
        .service
        .features_set(&f.admin, ui2_command("gw-bad-low", json!({"scope": "machine", "global_context_window": 999})))
        .await
        .is_err());
    assert!(f
        .service
        .features_set(
            &f.admin,
            ui2_command("gw-bad-high", json!({"scope": "machine", "global_context_window": 10_000_001}))
        )
        .await
        .is_err());
    assert!(f
        .service
        .provider_set_context_window(&f.admin, json!({"provider_id": "test", "context_window": 500}))
        .await
        .is_err());
    assert!(f
        .service
        .model_set_enabled(
            &f.admin,
            json!({"provider_id": "test", "model_id": "one", "override": {"context_window": 10_000_001}})
        )
        .await
        .is_err());

    // 3. 全局改为 300k：未覆盖的 test/one 变为 300k (global)，AGY 仍保持 512k (provider)
    f.service
        .features_set(&f.admin, ui2_command("gw-300k", json!({"scope": "machine", "global_context_window": 300_000})))
        .await
        .unwrap();
    assert_eq!(f.service.features_get(json!({"scope": "machine"})).unwrap()["global_context_window"], 300_000);
    let u1 = f.service.usage_get(json!({"session_id": sid})).unwrap();
    assert_eq!(u1["context_usage"]["context_window"], 300_000);
    assert_eq!(u1["context_usage"]["context_window_source"], "global");
    assert_eq!(f.service.registry.resolve_context_window("agy", "gemini-4-hydrogen").tokens, 512_000);

    // 4. 供应商通用设置覆盖全局：test 设为 400k -> test/one & test/two 均为 400k (provider)
    f.service
        .provider_set_context_window(&f.admin, json!({"provider_id": "test", "context_window": 400_000}))
        .await
        .unwrap();
    let u2 = f.service.usage_get(json!({"session_id": sid})).unwrap();
    assert_eq!(u2["context_usage"]["context_window"], 400_000);
    assert_eq!(u2["context_usage"]["context_window_source"], "provider");
    assert_eq!(f.service.registry.resolve_context_window("test", "two").tokens, 400_000);

    // 5. 模型单独设置覆盖供应商：test/one 设为 128k -> test/one=128k (model)，test/two 仍为 400k (provider)
    f.service
        .model_set_enabled(
            &f.admin,
            json!({"provider_id": "test", "model_id": "one", "override": {"context_window": 128_000}}),
        )
        .await
        .unwrap();
    let u3 = f.service.usage_get(json!({"session_id": sid})).unwrap();
    assert_eq!(u3["context_usage"]["context_window"], 128_000);
    assert_eq!(u3["context_usage"]["context_window_source"], "model");
    assert_eq!(f.service.registry.resolve_context_window("test", "two").tokens, 400_000);

    // 6. 重启后持久化仍然有效，且 model.list 返回三级结果
    let restarted = f.restart();
    let u4 = restarted.usage_get(json!({"session_id": sid})).unwrap();
    assert_eq!(u4["context_usage"]["context_window"], 128_000);
    assert_eq!(u4["context_usage"]["context_window_source"], "model");
    let ml = restarted.model_list(json!({"include_disabled": true}));
    assert_eq!(ml["global_context_window"], 300_000);
    assert_eq!(ml["provider_windows"]["test"]["effective_window"], 400_000);
    let one_item =
        ml["items"].as_array().unwrap().iter().find(|i| i["provider_id"] == "test" && i["model_id"] == "one").unwrap();
    assert_eq!(one_item["context_window"], 128_000);
    assert_eq!(one_item["context_window_source"], "model");
    assert_eq!(one_item["context_window_override"], 128_000);

    // 7. 留空清除模型覆盖 -> 回落到供应商 400k；再留空清除供应商 -> 回落到全局 300k
    restarted
        .model_set_enabled(
            &f.admin,
            json!({"provider_id": "test", "model_id": "one", "override": {"context_window": null}}),
        )
        .await
        .unwrap();
    let u5 = restarted.usage_get(json!({"session_id": sid})).unwrap();
    assert_eq!(u5["context_usage"]["context_window"], 400_000);
    assert_eq!(u5["context_usage"]["context_window_source"], "provider");

    restarted
        .provider_set_context_window(&f.admin, json!({"provider_id": "test", "context_window": null}))
        .await
        .unwrap();
    let u6 = restarted.usage_get(json!({"session_id": sid})).unwrap();
    assert_eq!(u6["context_usage"]["context_window"], 300_000);
    assert_eq!(u6["context_usage"]["context_window_source"], "global");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_opus_5_5_and_haiku_4_5_context_window_resolution() {
    let f = Fixture::new();
    f.service.registry.register(ProviderEntry {
        id: "claude-bridge".into(),
        kind: "claude-bridge".into(),
        base_url: "".into(),
        models: vec!["claude-opus-5-5".into(), "claude-haiku-4-5".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });

    // 1. Opus 5.5 在全局 256k 时生效 256k、不截断
    let r_opus_global = f.service.registry.resolve_context_window("claude-bridge", "claude-opus-5-5");
    assert_eq!(r_opus_global.tokens, 256_000);
    assert_eq!(r_opus_global.source.as_str(), "global");
    assert_eq!(r_opus_global.physical_window, Some(1_000_000));
    assert!(!r_opus_global.clamped);

    // 1b. 动态目录报 1M（生产里 Claude 桥的实际来源）只是物理窗口，不能变成模型单独设置
    f.service.registry.catalog.set_test_state(
        "claude-bridge",
        json!({
            "available": true,
            "models": ["claude-opus-5-5", "claude-haiku-4-5"],
            "model_capabilities": {"claude-opus-5-5": {"context_window": 1_000_000}}
        }),
    );
    let r_opus_dyn = f.service.registry.resolve_context_window("claude-bridge", "claude-opus-5-5");
    assert_eq!(r_opus_dyn.tokens, 256_000);
    assert_eq!(r_opus_dyn.source.as_str(), "global");
    assert_eq!(r_opus_dyn.physical_window, Some(1_000_000));
    assert_eq!(f.service.registry.model_context_window_override("claude-bridge", "claude-opus-5-5"), None);

    // 2. Opus 5.5 模型单独设 800k 时生效 800k、不截断
    f.service
        .model_set_enabled(
            &f.admin,
            json!({
                "provider_id": "claude-bridge",
                "model_id": "claude-opus-5-5",
                "override": {"context_window": 800_000}
            }),
        )
        .await
        .unwrap();
    let r_opus_800 = f.service.registry.resolve_context_window("claude-bridge", "claude-opus-5-5");
    assert_eq!(r_opus_800.tokens, 800_000);
    assert_eq!(r_opus_800.source.as_str(), "model");
    assert_eq!(r_opus_800.physical_window, Some(1_000_000));
    assert!(!r_opus_800.clamped);

    // 3. Haiku 4.5 设 256k（继承全局 256k 及模型单独设 256k）时截断到 200k
    let r_haiku_global = f.service.registry.resolve_context_window("claude-bridge", "claude-haiku-4-5");
    assert_eq!(r_haiku_global.tokens, 200_000);
    assert_eq!(r_haiku_global.source.as_str(), "global");
    assert_eq!(r_haiku_global.physical_window, Some(200_000));
    assert!(r_haiku_global.clamped);

    f.service
        .model_set_enabled(
            &f.admin,
            json!({
                "provider_id": "claude-bridge",
                "model_id": "claude-haiku-4-5",
                "override": {"context_window": 256_000}
            }),
        )
        .await
        .unwrap();
    let r_haiku_model = f.service.registry.resolve_context_window("claude-bridge", "claude-haiku-4-5");
    assert_eq!(r_haiku_model.tokens, 200_000);
    assert_eq!(r_haiku_model.source.as_str(), "model");
    assert_eq!(r_haiku_model.physical_window, Some(200_000));
    assert!(r_haiku_model.clamped);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn mistake_notes_global_setting_applies_to_all_sessions() {
    let f = Fixture::new();
    let create = |key: &str| {
        f.service.session_create(&f.admin, ui2_command(key, json!({"workspace_id":"isolated"}))).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let a = create("mistake-a");
    let b = create("mistake-b");
    assert_ne!(a, b);
    let get = |sid: &str| f.service.features_get(json!({"scope":"session", "id":sid})).unwrap()["features"].clone();
    assert_eq!(get(&a)["enable_mistake_notes"], Value::Null);
    assert_eq!(get(&b)["enable_mistake_notes"], Value::Null);

    f.service
        .features_set(
            &f.admin,
            ui2_command(
                "mistake-machine-on",
                json!({
                    "scope":"machine", "patch":{"enable_mistake_notes":true},
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.service.features_get(json!({"scope":"machine"})).unwrap()["features"]["enable_mistake_notes"], true);
    let c = create("mistake-c");
    assert_eq!(get(&a)["enable_mistake_notes"], true, "existing session immediately reflects global switch");
    assert_eq!(get(&b)["enable_mistake_notes"], true, "existing session immediately reflects global switch");
    assert_eq!(get(&c)["enable_mistake_notes"], true, "new session reflects global switch");

    f.service
        .features_set(
            &f.admin,
            ui2_command(
                "mistake-machine-off",
                json!({
                    "scope":"machine", "patch":{"enable_mistake_notes":false},
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(get(&a)["enable_mistake_notes"], Value::Null);
    assert_eq!(get(&b)["enable_mistake_notes"], Value::Null);
    assert_eq!(get(&c)["enable_mistake_notes"], Value::Null);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_output_limit_precedence_override_known_global() {
    let f = Fixture::new();
    f.service.registry.register(ProviderEntry {
        id: "claude-bridge".into(),
        kind: "claude-bridge".into(),
        base_url: "".into(),
        models: vec!["claude-sonnet-5-5".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    let item = |svc: &RuntimeService, p: &str, m: &str| {
        let ml = svc.model_list(json!({"include_disabled": true}));
        let it = ml["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["provider_id"] == p && i["model_id"] == m)
            .unwrap()
            .clone();
        (ml["global_max_output_tokens"].clone(), it)
    };
    // 未知模型：默认 131072，来源 default；已知模型保持目录值
    let (g, one) = item(&f.service, "test", "one");
    assert_eq!(g, 131_072);
    assert_eq!(one["max_output_tokens"], 131_072);
    assert_eq!(one["max_output_source"], "default");
    let (_, known) = item(&f.service, "claude-bridge", "claude-sonnet-5-5");
    let known_out = known["max_output_tokens"].clone();
    assert_eq!(known["max_output_source"], "known");

    // 范围校验
    assert!(f
        .service
        .features_set(&f.admin, ui2_command("mo-low", json!({"scope": "machine", "default_max_output_tokens": 10})))
        .await
        .is_err());
    assert!(f
        .service
        .model_set_enabled(
            &f.admin,
            json!({"provider_id": "test", "model_id": "one", "override": {"max_output_tokens": 0}})
        )
        .await
        .is_err());

    // 全局改值：未知模型跟随，已知模型不变
    f.service
        .features_set(&f.admin, ui2_command("mo-64k", json!({"scope": "machine", "default_max_output_tokens": 65_536})))
        .await
        .unwrap();
    assert_eq!(f.service.features_get(json!({"scope": "machine"})).unwrap()["default_max_output_tokens"], 65_536);
    let (_, one) = item(&f.service, "test", "one");
    assert_eq!(one["max_output_tokens"], 65_536);
    let (_, known) = item(&f.service, "claude-bridge", "claude-sonnet-5-5");
    assert_eq!(known["max_output_tokens"], known_out);

    // 按模型覆盖优先于全局默认；同供应商另一模型仍用全局
    f.service
        .model_set_enabled(
            &f.admin,
            json!({"provider_id": "test", "model_id": "one", "override": {"max_output_tokens": 32_000}}),
        )
        .await
        .unwrap();
    let (_, one) = item(&f.service, "test", "one");
    assert_eq!(one["max_output_tokens"], 32_000);
    assert_eq!(one["max_output_source"], "override");
    assert_eq!(one["max_output_override"], 32_000);
    let (_, two) = item(&f.service, "test", "two");
    assert_eq!(two["max_output_tokens"], 65_536);

    // 重启后保留；清除覆盖回落到全局；清除全局回到 131072
    let restarted = f.restart();
    let (g, one) = item(&restarted, "test", "one");
    assert_eq!(g, 65_536);
    assert_eq!(one["max_output_tokens"], 32_000);
    restarted
        .model_set_enabled(
            &f.admin,
            json!({"provider_id": "test", "model_id": "one", "override": {"max_output_tokens": null}}),
        )
        .await
        .unwrap();
    let (_, one) = item(&restarted, "test", "one");
    assert_eq!(one["max_output_tokens"], 65_536);
    restarted
        .features_set(&f.admin, ui2_command("mo-clear", json!({"scope": "machine", "default_max_output_tokens": null})))
        .await
        .unwrap();
    let (_, one) = item(&restarted, "test", "one");
    assert_eq!(one["max_output_tokens"], 131_072);
    assert_eq!(one["max_output_source"], "default");
}
