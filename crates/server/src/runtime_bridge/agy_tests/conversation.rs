//! The conversation that AGY keeps for a session: start, resume, stop and failure of its turns.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_images_are_skipped_with_replayable_warning() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    mock.push(vec![agy_init_line("image-conv"), agy_result_line("image-conv", "ok")], Duration::ZERO);
    install_agy(&f.service.registry, Arc::clone(&mock));
    let sid = create_agy_session(&f).await;
    register_mcp(&f.service.registry, &sid);
    let mut message = user_message("describe");
    message
        .blocks
        .push(Block::Image { blob: harness_types::BlobRef::from_bytes(b"secret-image", "image/png"), alt_text: None });
    let request = PreparedRequest {
        session_id: SessionId::new(&sid),
        run_id: RunId::new("image-run"),
        step_id: StepId::new("image-step"),
        provider_id: ProviderId::new("agy"),
        model_id: "gemini-4-hydrogen-low".into(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Medium,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers: vec![],
        messages: vec![message],
        tools_schema: json!([]),
        max_output_tokens: 256,
    };
    let mut stream = f.service.registry.run_step(request, CancellationToken::new()).await.unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    assert!(f.events(&sid, "provider.warning").iter().any(|e| e["code"] == "AGY_IMAGES_SKIPPED"));
    let stdin = mock.stdin.lock().unwrap().join("\n");
    assert!(stdin.contains("describe"));
    assert!(!stdin.contains("image/png"));
    assert!(!stdin.contains("secret-image"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_constraint_is_not_sent_to_the_agy_bridge() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    let sid = create_agy_session(&f).await;
    let text = "user-confirmed-only-for-native-http";
    f.service
        .session_update(
            &f.admin,
            command(
                "agy-rule",
                json!({
                    "session_id": sid, "expected_seq": f.seq(&sid),
                    "patch": {"session_constraint": {"text": text, "confirmed": true}}
                }),
            ),
        )
        .await
        .unwrap();

    mock.push(vec![agy_init_line("card-agy"), agy_result_line("card-agy", "fixture response")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "agy-rule-turn",
                json!({
                    "session_id": sid, "skip_prefetch": true,
                    "content":[{"type":"text","text":"bridge fixture request"}]
                }),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;

    assert_eq!(mock.call_count(), 1);
    assert!(!mock.last_argv().contains(text));
    let stdin = mock.stdin.lock().unwrap();
    assert!(stdin[0].contains("bridge fixture request"));
    assert!(!stdin[0].contains(text));
    assert_eq!(
        f.service.session_get(json!({"session_id": sid})).unwrap()["summary"]["session_constraint"]["text"],
        text
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_resumes_persisted_agy_conversation() {
    let f = Fixture::new();
    let sid = f.create();
    let mock1 = Arc::new(AgyMock::new());
    mock1.push(vec![agy_init_line("conv-serving-1"), agy_result_line("conv-serving-1", "hi")], Duration::ZERO);
    install_agy(&f.service.registry, mock1.clone());
    register_mcp(&f.service.registry, &sid);

    let events = run_agy_step(&f.service.registry, &sid, "run-1").await;
    finish_raw_run(&f, &sid, "run-1");
    assert!(events.iter().any(|e| matches!(e, ModelEvent::TextDelta { text } if text == "hi")));
    assert_eq!(
        load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(),
        Some("conv-serving-1"),
        "CheckpointCaptured must be persisted"
    );

    // 模拟进程重启：全新 registry + 全新 AgyBridge（内存为空），同一个 store。
    let registry2 = Arc::new(ProviderRegistry::new(f.service.dispatcher.clone()));
    let service2 = RuntimeService::new(
        f.service.store.clone(),
        f.service.dispatcher.clone(),
        Arc::clone(&registry2),
        f.service.default_bindings.lock().unwrap().clone(),
    )
    .unwrap();
    let mock2 = Arc::new(AgyMock::new());
    mock2.push(vec![agy_init_line("conv-serving-1"), agy_result_line("conv-serving-1", "again")], Duration::ZERO);
    install_agy(&registry2, mock2.clone());
    register_mcp(&registry2, &sid);
    let events2 = run_agy_step(&registry2, &sid, "run-2").await;
    finish_raw_run(&f, &sid, "run-2");
    assert!(events2.iter().any(|e| matches!(e, ModelEvent::TextDelta { text } if text == "again")));
    assert!(
        mock2.last_argv().contains("--conversation conv-serving-1"),
        "restarted bridge must resume the persisted conversation: {}",
        mock2.last_argv()
    );
    assert_eq!(load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(), Some("conv-serving-1"));

    // 后端静默另起新会话时，必须显式发出 provider.warning，而不是当作新会话。
    mock2.push(vec![agy_init_line("conv-unexpected"), agy_result_line("conv-unexpected", "reset")], Duration::ZERO);
    let _ = run_agy_step(&registry2, &sid, "run-3").await;
    let warnings = f.events(&sid, "provider.warning");
    assert!(
        warnings.iter().any(|w| w["message"].as_str().unwrap_or_default().contains("BACKEND_CONTEXT_RESET")),
        "expected BACKEND_CONTEXT_RESET warning, got {warnings:?}"
    );
    service2.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn unarchive_re_registers_mcp_and_turn_succeeds() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    let sid = create_agy_session(&f).await;
    let _ = f.service.ensure_session(&sid).unwrap();
    assert!(f.service.registry.agy_mcp().session_env(&sid).is_ok());

    f.service
        .session_update(
            &f.admin,
            command(
                "archive-session",
                json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"archived": true}}),
            ),
        )
        .await
        .unwrap();
    assert!(f.service.registry.agy_mcp().session_env(&sid).is_err(), "archiving deregisters MCP");

    f.service
        .session_update(
            &f.admin,
            command(
                "unarchive-session",
                json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"archived": false}}),
            ),
        )
        .await
        .unwrap();
    assert!(f.service.registry.agy_mcp().session_env(&sid).is_ok(), "un-archiving must re-register the MCP session");

    mock.push(vec![agy_init_line("conv-unarchive"), agy_result_line("conv-unarchive", "ok")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-after-unarchive",
                json!({"session_id": sid, "skip_prefetch": true,
                    "content": [{"type": "text", "text": "hi"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["text"], "ok");
    assert_eq!(mock.call_count(), 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_interrupt_does_not_cancel_started_agy_turn() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    let sid = create_agy_session(&f).await;
    let _ = f.service.ensure_session(&sid).unwrap();

    // 长跑回合：只发 init，不产生 result，保持 5 秒（直到被取消）。
    mock.push(vec![agy_init_line("conv-stale")], Duration::from_secs(5));
    f.service
        .turn_send(
            &f.admin,
            command(
                "start-turn",
                json!({"session_id": sid, "skip_prefetch": true,
                    "content": [{"type": "text", "text": "long"}]}),
            ),
        )
        .await
        .unwrap();

    let start = std::time::Instant::now();
    let bridge = f.service.registry.agy_bridge().expect("agy bridge");
    while !bridge.has_active_turn(&sid) {
        assert!(start.elapsed() < Duration::from_secs(10), "agy turn never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let active_run = bridge.active_turn_run_id(&sid).expect("active run");

    // 针对旧 run 的延迟停止请求：不得取消刚开始的新回合。
    let stale_run = format!("{sid}-run-999");
    let stale = f
        .service
        .turn_interrupt(&f.admin, command("stale-stop", json!({"session_id": sid, "run_id": stale_run})))
        .await
        .unwrap();
    assert_eq!(stale["status"], "already_terminal");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(bridge.has_active_turn(&sid), "a stop request for an old run cancelled the newly started agy turn");
    assert_eq!(mock.killed_count(), 0);

    // 真正匹配 run_id 的停止请求才应生效。
    let real = f
        .service
        .turn_interrupt(&f.admin, command("real-stop", json!({"session_id": sid, "run_id": active_run})))
        .await
        .unwrap();
    assert_eq!(real["status"], "requested");
    let start = std::time::Instant::now();
    while bridge.has_active_turn(&sid) {
        assert!(start.elapsed() < Duration::from_secs(5), "turn did not stop");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The bridge exits before the server's detached turn task commits its result.
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("server did not finalize the interrupted turn");
}

// Both interrupt and steer use this exact await/fallback path. The controlled
// cancel stub cannot return until A has exited and B's receiver is installed.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_cancel_handoff_during_actor_await_does_not_cancel_replacement() {
    for (was_cancelling, actor_cancelled) in [(true, true), (true, false), (false, false)] {
        let f = Fixture::new();
        let mock = Arc::new(AgyMock::new());
        let bridge = install_agy(&f.service.registry, mock.clone());
        let sid = "handoff";
        mock.push(vec![agy_init_line("conv-handoff")], Duration::from_secs(30));
        mock.push(vec![agy_init_line("conv-handoff")], Duration::from_secs(30));
        let mut a = bridge
            .run_turn(sid, "A", "gemini-4-hydrogen-low", ".", vec![], "A", None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(bridge.active_turn_run_id(sid).as_deref(), Some("A"));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let cancel_stub = async {
            entered_tx.send(()).unwrap();
            resume_rx.await.unwrap();
            Ok::<_, Error>(actor_cancelled)
        };
        let request = cancel_with_agy_fallback(Some(&bridge), sid, Some("A"), was_cancelling, cancel_stub);
        let handoff = async {
            entered_rx.await.unwrap();
            assert!(bridge.signal_run_cancel(sid, "A"));
            while a.next().await.is_some() {}
            let b = bridge
                .run_turn(sid, "B", "gemini-4-hydrogen-low", ".", vec![], "B", None, CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(bridge.active_turn_run_id(sid).as_deref(), Some("B"));
            let kills = mock.killed_count();
            resume_tx.send(()).unwrap();
            (b, kills)
        };
        let (result, (mut b, kills)) =
            tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(request, handoff) }).await.unwrap();
        assert_eq!(result.unwrap(), (actor_cancelled, false), "stale request must enqueue no cancel to B");
        // The send result above proves no cancel was enqueued, independently of
        // when the consumer runs; also check its state and the process kill count.
        assert!(!bridge.is_turn_cancelling(sid));
        assert_eq!(mock.killed_count(), kills);
        assert_eq!(bridge.active_turn_run_id(sid).as_deref(), Some("B"));
        let current = cancel_with_agy_fallback(Some(&bridge), sid, Some("B"), false, async { Ok::<_, Error>(false) })
            .await
            .unwrap();
        assert_eq!(current, (false, true), "current run must receive a cancel");
        tokio::time::timeout(Duration::from_secs(30), async { while b.next().await.is_some() {} }).await.unwrap();
        assert!(mock.killed_count() > kills, "matching current run must still be killed");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_resident_stop_overtakes_blocked_rpc_on_same_websocket() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMessage};
    let f = Fixture::new();
    let sid = f.create();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, brain_dir: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    mock.push(vec![agy_init_line("stop-live")], Duration::from_secs(30));
    let mut stream = bridge
        .run_turn_with_options(
            &sid,
            "held-gate",
            "gemini-4-hydrogen-low",
            ".",
            vec![],
            "short",
            harness_providers::AgyTurnOptions { resident: true, ..Default::default() },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let allow = auth::Allowlist::new(vec![host.clone()], vec![format!("http://{host}")]).unwrap();
    let server = crate::Server::new(f.service.store.clone(), allow).unwrap().with_runtime(f.service.clone());
    let token = auth::load_or_create_key(&f._dir.path().join("auth")).unwrap();
    let serving = tokio::spawn(async move { axum::serve(listener, server.router()).await.unwrap() });
    let mut request = format!("ws://{host}/rpc").into_client_request().unwrap();
    request.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
    request.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let frame = |id: &str, method: &str, params: Value| {
        WsMessage::Text(
            json!({
                "id":id,"jsonrpc":"2.0","method":method,"params":params,
            })
            .to_string()
            .into(),
        )
    };
    ws.send(frame(
        "init",
        "initialize",
        json!({
            "client":{"name":"test","version":"1"},"client_instance_id":"stop-test",
            "protocol":{"major":1,"min_minor":0,"max_minor":0}
        }),
    ))
    .await
    .unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    assert!(serde_json::from_str::<Value>(reply.to_text().unwrap()).unwrap()["result"].is_object());

    let gate = f.service.update_gate.lock().await;
    ws.send(frame(
        "settings",
        "session.update",
        command(
            "settings-first",
            json!({
                "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"thinking":"low"}
            }),
        ),
    ))
    .await
    .unwrap();
    ws.send(frame(
        "stop",
        "turn.interrupt",
        command(
            "early-stop",
            json!({
                "session_id":sid,"run_id":"held-gate"
            }),
        ),
    ))
    .await
    .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(30), ws.next())
        .await
        .expect("stop must get a reply while the ordinary RPC is blocked")
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(response["id"], "stop");
    assert_eq!(response["result"]["status"], "requested");
    let cancelled = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = stream.next().await {
            if matches!(ev, Err(ProviderError::Cancelled)) {
                return true;
            }
        }
        false
    })
    .await;
    drop(gate);
    assert_eq!(cancelled, Ok(true));
    let reply = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
    let response: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(response["id"], "settings");
    assert!(response["result"].is_object(), "{response}");
    ws.close(None).await.unwrap();
    serving.abort();
    let _ = serving.await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_timeout_is_visible_terminal_idle_and_retryable_after_backend_switch() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            idle_timeout: Duration::from_millis(500),
            turn_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service.session_update(&f.admin,command("switch-agy-timeout",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"explicit_model":"agy/gemini-4-hydrogen-low","thinking":"low"}}))).await.unwrap();
    mock.push(vec![], Duration::from_secs(5));
    f.service
        .turn_send(
            &f.admin,
            command(
                "silent-agy",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hello"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let finished = f.events(&sid, "run.finished");
    assert_eq!(finished[0]["status"], "failed");
    assert!(finished[0]["reason"].as_str().unwrap().contains("AGY_TIMEOUT"));
    let state: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT state FROM session WHERE id=?1", [&sid], |r| r.get(0))?))
        .unwrap();
    assert_eq!(state, "idle");
    assert!(f.events(&sid, "provider.warning").iter().any(|w| w["code"] == "AGY_STARTING"));
    assert!(mock.killed_count() > 0);
    mock.push(vec![agy_init_line("retry-ok"), agy_result_line("retry-ok", "retry succeeded")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "retry-agy",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"retry"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded");
    let thinking: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT MAX(raw_thinking_tokens) FROM message WHERE session_id=?1 AND role='assistant'",
                [&sid],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(thinking, 1);
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_resident_feature_explicit_off_and_records_provider_warning_on_fallback() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service.session_update(&f.admin,command("switch-agy-res",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"explicit_model":"agy/gemini-4-hydrogen-low","thinking":"low"}}))).await.unwrap();
    // Turn 1 with agy_resident explicitly off: goes straight to -p mode, no fallback warning.
    f.service
        .features_set(
            &f.admin,
            command("disable-res", json!({"scope":"session","id":sid,"patch":{"agy_resident":false}})),
        )
        .await
        .unwrap();
    mock.push(vec![agy_init_line("conv-r1"), agy_result_line("conv-r1", "print ok")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-default-off",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hi"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded");
    assert!(!f
        .events(&sid, "provider.warning")
        .iter()
        .any(|w| w["message"].as_str().is_some_and(|m| m.contains("AGY_RESIDENT_FALLBACK"))));
    // Enable agy_resident=true via features.set; AgyMock has no PTY runner so it must warn and fall back to -p cleanly.
    f.service
        .features_set(
            &f.admin,
            command("enable-res", json!({"scope":"session","id":sid,"patch":{"agy_resident":true}})),
        )
        .await
        .unwrap();
    mock.push(vec![agy_init_line("conv-r1"), agy_result_line("conv-r1", "fallback ok")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-res-fb",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hi2"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded");
    assert!(f
        .events(&sid, "provider.warning")
        .iter()
        .any(|w| w["message"].as_str().is_some_and(|m| m.contains("AGY_RESIDENT_FALLBACK"))));
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_cache_expiry_uses_actual_agy_backend_and_survives_restart() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    let sid = f.create();
    f.service.registry.configure_catalog(
        f._dir.path().join("config.json"),
        vec![harness_providers::catalog::ProviderConfig {
            id: "test".into(),
            kind: "anthropic".into(),
            base_url: "http://127.0.0.1:1".into(),
            api_key_env: "PATH".into(),
            models: vec!["one".into()],
            ..Default::default()
        }],
    );
    f.service.registry.set_test_availability("test", false);
    f.service.registry.set_test_availability("agy", true);
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    f.service.store.write_with(|tx,_|{tx.execute("UPDATE tier_binding SET fallback_provider_id='agy',fallback_model_id='gemini-4-hydrogen-low',fallback_thinking='low'",[])?;Ok(())}).unwrap();
    mock.push(vec![agy_init_line("cache-agy"), agy_result_line("cache-agy", "fallback answer")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "cache-fallback",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"answer"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded", "{:?}", f.events(&sid, "run.finished"));
    let raw: String = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT value_json FROM meta WHERE key=?1", [format!("cache_activity:{sid}")], |r| {
                r.get(0)
            })?)
        })
        .unwrap();
    let record: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(record["provider_id"], "agy");
    assert_eq!(record["expires_at_ms"].as_i64().unwrap() - record["at_ms"].as_i64().unwrap(), 300_000);
    let ttl = f.service.usage_get(json!({"session_id":sid})).unwrap()["cache_ttl_remaining_ms"].as_i64().unwrap();
    assert!(ttl > 290_000 && ttl <= 300_000, "{ttl}");
    let restored = f.restart();
    assert_eq!(restored.usage_get(json!({"session_id":sid})).unwrap()["cache_backend"], "agy");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_multi_step_cumulative_usage_does_not_overwrite_context_snapshot_or_trigger_false_handoff() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    mock.push(
        vec![
            agy_init_line("conv-run5-repro"),
            json!({
                "event":"step_update",
                "step_update":{
                    "conversation_id":"conv-run5-repro",
                    "step_index":1,
                    "step_type":"agent_response",
                    "state":"DONE",
                    "usage":{"input_tokens":17427,"cache_read_tokens":0,"output_tokens":500}
                }
            })
            .to_string(),
            json!({
                "event":"step_update",
                "step_update":{
                    "conversation_id":"conv-run5-repro",
                    "step_index":3,
                    "step_type":"agent_response",
                    "state":"DONE",
                    "usage":{"input_tokens":9500,"cache_read_tokens":108331,"output_tokens":800}
                }
            })
            .to_string(),
            json!({
                "event":"result",
                "result":{
                    "conversation_id":"conv-run5-repro",
                    "status":"SUCCESS",
                    "response":"done",
                    "usage":{"input_tokens":121915,"cache_read_tokens":994979,"output_tokens":26748}
                }
            })
            .to_string(),
        ],
        Duration::ZERO,
    );
    install_agy(&f.service.registry, Arc::clone(&mock));
    let sid = create_agy_session(&f).await;
    register_mcp(&f.service.registry, &sid);
    f.service
        .turn_send(
            &f.admin,
            command(
                "agy-run5-ctx",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"go"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;

    let ctx_events = f.events(&sid, "context.usage");
    assert!(
        ctx_events.iter().all(|e| e["context_tokens"].as_u64() != Some(1_116_894)),
        "cumulative turn usage must never overwrite context.usage: {ctx_events:?}"
    );
    assert!(
        ctx_events.iter().any(|e| e["context_tokens"].as_u64() == Some(117_831)),
        "final per-step ContextSnapshot (117,831) must be recorded: {ctx_events:?}"
    );
    assert!(
        f.events(&sid, "context.activated").is_empty(),
        "46% real context (117.8k / 256k) must not trigger a false forced skeletal_handoff"
    );
    let usage = f.service.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(usage["context_usage"]["context_tokens"], 117_831);
}
