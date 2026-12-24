//! Rewind and squash of a session whose conversation lives in AGY.

use super::*;

// 取消后立即回退：终态前正文和笔记已完成 / Finalize partial text and notes before an immediate post-cancel revert.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_r1_cancel_then_immediate_revert_waits_for_partial_finalization() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "seed".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "cancel-seed",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let cp =
        f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    let partial = r#"discard partial <note kind="progress" status="active">discard note</note>"#;
    *f.model.pause_after_first.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: partial.into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "cancel-partial",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"discard branch"}]}),
            ),
        )
        .await
        .unwrap();
    let run = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let live = f.service.registry.run_live_states.lock().unwrap().iter().find_map(|(run, st)| {
                if st.lock().unwrap().text.contains("discard partial") {
                    Some(run.clone())
                } else {
                    None
                }
            });
            if let Some(run) = live {
                break run;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.service.turn_interrupt(&f.admin, command("cancel-now", json!({"session_id":sid,"run_id":run}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "cancel-revert",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":"context_only"}),
            ),
        )
        .await
        .unwrap();
    let before = f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    assert!(!before["messages"].to_string().contains("discard"));
    let ordering: Vec<String> = f
        .service
        .store
        .read_with(|c| {
            let mut q = c.prepare("SELECT type FROM event WHERE stream_id=?1 AND run_id=?2 ORDER BY seq")?;
            let rows = q.query_map((&sid, &run), |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
        .unwrap();
    assert!(ordering.contains(&"message.finalized".to_owned()));
    assert!(ordering.contains(&"note.recorded".to_owned()));
    assert_eq!(ordering.last().unwrap(), "run.finished");
    let actor = f.service.ensure_session(&sid).unwrap().context_snapshot().await.unwrap();
    let replay = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap();
    assert_eq!(
        serde_json::to_value(actor.window_messages).unwrap(),
        serde_json::to_value(replay.window_messages).unwrap()
    );
    assert_eq!(f.restart().session_get(json!({"session_id":sid,"include":"timeline"})).unwrap(), before);
}

// W17: 后端发件箱失败不确认；重启仍可重试 / Failed backend streams never acknowledge the durable outbox.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_backend_context_outbox_ack_only_after_finished_and_survives_restart() {
    let f = Fixture::new();
    let sid = f.create();
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command("handoff", json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"skeletal_handoff"})),
        )
        .await
        .unwrap();
    let (seq, spec) = pending_backend_context(&f.service.store, &sid, "claude").unwrap().unwrap();
    assert_eq!(spec.reason, harness_types::events::ContextActivationReason::SkeletalHandoff);
    let failed = BackendStreamAdapter {
        inner: Box::pin(futures_util::stream::iter(vec![Err(ProviderError::Protocol {
            message: "injected failure".into(),
        })])),
        dispatcher: f.service.dispatcher.clone(),
        session_id: sid.clone(),
        run_id: "failed".into(),
        expected_resume_ref: None,
        resume_ref_of: Arc::new(|_| None),
        checkpoint_sink: Some(BackendCheckpointSink {
            store: f.service.store.clone(),
            session_id: sid.clone(),
            backend_kind: "claude".into(),
        }),
        persisted_ref: None,
        warned_divergence: false,
        checkpoints_committed: true,
        pending_context_ack: Some(seq),
    };
    assert!(failed.into_stream().next().await.unwrap().is_err());
    let restarted = f.restart();
    assert_eq!(pending_backend_context(&restarted.store, &sid, "claude").unwrap().unwrap().0, seq);
    let succeeded = BackendStreamAdapter {
        inner: Box::pin(futures_util::stream::iter(vec![Ok(BackendEvent::Model(ModelEvent::Finished {
            finish_reason: "stop".into(),
            native_finish_reason: None,
        }))])),
        dispatcher: f.service.dispatcher.clone(),
        session_id: sid.clone(),
        run_id: "success".into(),
        expected_resume_ref: None,
        resume_ref_of: Arc::new(|_| None),
        checkpoint_sink: Some(BackendCheckpointSink {
            store: f.service.store.clone(),
            session_id: sid.clone(),
            backend_kind: "claude".into(),
        }),
        persisted_ref: None,
        warned_divergence: false,
        checkpoints_committed: true,
        pending_context_ack: Some(seq),
    };
    assert!(succeeded.into_stream().next().await.unwrap().is_ok());
    assert!(pending_backend_context(&restarted.store, &sid, "claude").unwrap().is_none());
    assert!(pending_backend_context(&restarted.store, &sid, "agy").unwrap().is_some());
}

// RPC 省略目标时也必须解析最近 squash，并在提交前拒绝不可交付锚点 / Validate the fallback squash boundary before an implicit RPC commit.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_r1_rpc_implicit_squash_checks_fallback_native_deliverability() {
    let f = Fixture::new();
    let sid = f.create();
    *f.model.caps.lock().unwrap() = Some(RequestCapabilities::native_api(200_000));
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "seed".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "implicit-seed",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let cp =
        f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command(
                "first-squash",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"rewind_squash","target_checkpoint_id":cp}),
            ),
        )
        .await
        .unwrap();
    // 以无活进程白名单的 Claude 供应商复现不可交付状态 / Install a Claude provider with no live whitelist to reproduce undeliverability.
    let bridge = Arc::new(ClaudeBridge::new(Default::default()));
    let mut report = harness_providers::claude_bridge::ClaudeSelfCheckReport::degraded("fixture");
    report.capabilities.rewind_available = true;
    bridge.apply_self_check_report(report);
    f.service.registry.set_claude_bridge(bridge);
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://claude".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let before = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    assert!(before["active_checkpoint_id"].as_str().unwrap().starts_with("ckpt-squash"));
    let error = f
        .service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command("implicit-second", json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"rewind_squash"})),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, -32019);
    assert_eq!(error.message, "UNSAFE_REWIND_ANCHOR");
    assert_eq!(f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap(), before);
}

// 不安全的订阅检查点必须在 RPC 变更之前拒绝 / Reject unsafe subscription checkpoints before RPC mutation.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_unsafe_native_checkpoint_rpc_has_no_side_effects() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "checkpoint seed".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "unsafe-seed",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]
                }),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let before = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(Default::default()));
    let mut report = harness_providers::claude_bridge::ClaudeSelfCheckReport::degraded("fixture");
    report.capabilities.rewind_available = true;
    bridge.apply_self_check_report(report);
    f.service.registry.set_claude_bridge(bridge);
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://claude".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    for (method, mode) in [("session.revert", "both"), ("session.compact", "rewind_squash")] {
        let error = f
            .service
            .session_context_mutate(
                &f.admin,
                method,
                command(
                    method,
                    json!({
                        "session_id":sid,"expected_seq":before["view_revision"],
                        "target_checkpoint_id":before["active_checkpoint_id"],"mode":mode
                    }),
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, -32019);
        assert_eq!(error.message, "UNSAFE_REWIND_ANCHOR");
        assert_eq!(f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap(), before);
    }
    assert!(f.service.validate_native_target(&sid, &ProviderId::new("test"), Some("unobserved-uuid")).is_err());
}

// 白名单丢失必须作为持久失败暴露，不能悄悄继续 / Whitelist loss must be a durable failure, never silent continuation.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_rewind_whitelist_loss_is_a_durable_user_visible_failure() {
    let f = Fixture::new();
    let sid = f.create();
    *f.model.failure.lock().unwrap() = Some(ProviderError::Protocol {
        message: "[REWIND_WHITELIST_LOST] scheduled rewind lost its live whitelist".into(),
    });
    f.service
        .turn_send(
            &f.admin,
            command(
                "lost-whitelist",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue after rewind"}]
                }),
            ),
        )
        .await
        .unwrap();
    let terminal = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(event) = f.events(&sid, "run.finished").first() {
                break event.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(terminal["status"], "failed");
    assert!(terminal["reason"].as_str().unwrap().contains("REWIND_WHITELIST_LOST"));
    let restarted = f.restart();
    let reason: String = restarted
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT json_extract(payload_json,'$.reason') FROM event WHERE stream_id=?1 AND type='run.finished'",
                [&sid],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert!(reason.contains("REWIND_WHITELIST_LOST"));
}

// AGY 明确退化为抽骨换窗，新 conversation 必须携带前缀并告警。
// AGY explicitly degrades to skeletal handoff, with a prefixed new conversation and warnings.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_agy_squash_degrades_to_warned_handoff_and_new_conversation() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let initial = install_agy(&f.service.registry, mock.clone());
    let agents = f._dir.path().join("agents-w17");
    let mut config = initial.config().clone();
    config.agents_dir = Some(agents.clone());
    let bridge = Arc::new(AgyBridge::with_runner(config, mock.clone()));
    f.service.registry.set_agy_bridge(bridge.clone());
    let sid = create_agy_session(&f).await;
    mock.push(vec![agy_init_line("conv-old"), agy_result_line("conv-old", "W17_AGY_T1")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "agy-first",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"remember W17_AGY_T1"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let tower = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    let child_cancel = CancellationToken::new();
    let child_done = CancellationToken::new();
    // A live registry entry after the squash cutoff. Mark its wait handle ready so a
    // regression is reported by the cancellation assertion rather than a hanging test.
    child_done.cancel();
    f.service.registry.subagent_runs.lock().unwrap().insert(
        "w17-live-child".into(),
        subagent_background::LiveRun {
            hot: None,
            parent: sid.clone(),
            cancel: child_cancel.clone(),
            done: child_done,
            dispatch_seq: Some(f.seq(&sid).parse::<u64>().unwrap() + 1),
            readonly: false,
            started_ms: 0,
            next_turn: None,
        },
    );
    let result=f.service.session_context_mutate(&f.admin,"session.compact",command("agy-squash",json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":tower["active_checkpoint_id"],"mode":"rewind_squash"}))).await.unwrap();
    assert_eq!(result["squash_outcome"]["outcome"], "degrade_to_handoff_only");
    f.service.registry.subagent_runs.lock().unwrap().remove("w17-live-child");
    assert!(!child_cancel.is_cancelled(), "rotate-only compact must not cancel a live child");
    let after = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    assert_eq!(result["epoch_id"], after["tower_summary"]["epoch_id"]);
    assert_ne!(result["epoch_id"], tower["tower_summary"]["epoch_id"]);
    mock.push(vec![agy_init_line("conv-new"), agy_result_line("conv-new", "remembered")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "agy-next",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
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
    assert!(!mock.last_argv().contains("--conversation conv-old"));
    let agent = std::fs::read_to_string(agents.join(format!("harness-{sid}")).join("agent.md")).unwrap();
    assert!(agent.contains("W17_AGY_T1"), "{agent}");
    let warnings = f.events(&sid, "provider.warning");
    assert!(warnings.iter().any(|w| w["code"] == "SQUASH_HANDOFF_ONLY"));
    assert!(warnings.iter().any(|w| w["code"] == "AGY_HANDOFF_REBUILD"));
    assert_eq!(load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(), Some("conv-new"));
    bridge.close_session(&sid);
}
