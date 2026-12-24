//! What a session does after a hot switch that it asked for itself.

use super::*;
use crate::runtime_bridge::test_support::{command, Fixture};

/// Synthetic ChatGPT provider; no network, subscription SDK or keeper socket.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_native_deployer_continues_one_run_after_writer_handoff() {
    let f = Fixture::new();
    let test_provider = || ProviderEntry {
        id: "test".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec!["one".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    };
    let old = &f.service;
    old.registry.register(test_provider());
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let releases = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let queued = releases.clone();
    let weak = Arc::downgrade(old);
    old.registry.agy_mcp().set_hot_deployer(move |sid, _| {
        let weak = weak.clone();
        let queued = queued.clone();
        Box::pin(async move {
            weak.upgrade().unwrap().hot_arm_session(&sid, 43).await?;
            queued.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"ok":true,"status":"queued","deploy_id":43}))
        })
    });
    let workspace = f._dir.path().join("native-hot-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = old
        .session_create(
            &f.admin,
            command(
                "native-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "baseline_tier":"low",
                    "features_override":{"tool_surface_mode":"classic_tools","enable_rationale":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().extend([
        vec![
            ModelEvent::ToolCall {
                call_id: CallId::new("write-once"),
                name: "write".into(),
                input: json!({"path":"written.txt", "content":"synthetic once"}),
            },
            ModelEvent::ToolCall {
                call_id: CallId::new("deploy-once"),
                name: "deploy_hot".into(),
                input: json!({"release_dir": f._dir.path()}),
            },
        ],
        vec![ModelEvent::TextDelta { text: "continued after cutover".into() }],
    ]);
    old.turn_send(
        &f.admin,
        command(
            "native-send",
            json!({
                "session_id":sid, "content":[{"type":"text","text":"write and deploy"}], "skip_prefetch":true
            }),
        ),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while releases.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("native deploy tool did not arm its own run");
    let gate = crate::HotWriteGate::default();
    let manifest = old.hot_fence_manifest(43, &gate).await.unwrap();
    let packed: Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!(packed["native_turns"].as_array().unwrap().len(), 1);
    assert_eq!(f.model.requests.lock().unwrap().len(), 1, "old brain sent a follow-up after arming");
    old.hot_commit_detach(43, &manifest).await.unwrap();

    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(test_provider());
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    registry.agy_mcp().set_hot_deployer(|_, _| Box::pin(async { Err("must not replay deploy".into()) }));
    let new = Arc::new(RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    ));
    f.restarts.lock().unwrap().push(new.clone());
    assert!(new.registry.get_provider("chatgpt").is_none(), "the successor skipped cold initialization");
    new.hot_bind_manifest(&manifest).await.unwrap();
    let builtin =
        new.registry.get_provider("chatgpt").expect("the ChatGPT route must exist before GO, not after discovery");
    assert_eq!(builtin.kind, "chatgpt");
    assert!(builtin.provider.is_some());
    assert!(
        new.registry.initial_provider_check("chatgpt").is_none(),
        "adopted native turns must not wait for network discovery"
    );
    new.hot_attach_after_go(&manifest).await.unwrap();
    assert_eq!(f.model.requests.lock().unwrap().len(), 1, "request before serving acknowledgment");
    let verdict = "synthetic switched to new brain";
    new.hot_resume_native(43, Some(&sid), Some(verdict)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("adopted native turn did not finish");
    let reqs = f.model.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].run_id, reqs[0].run_id);
    assert_ne!(reqs[1].step_id, reqs[0].step_id);
    let input = serde_json::to_string(&reqs[1].messages).unwrap();
    assert!(input.contains("deploy-once") && input.contains("queued") && input.contains(verdict), "{input}");
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert_eq!(f.events(&sid, "run.started").len(), 1);
    assert_eq!(f.events(&sid, "run.finished").len(), 1);
    assert_eq!(std::fs::read_to_string(workspace.join("written.txt")).unwrap(), "synthetic once");
    assert_eq!(
        f.events(&sid, "tool.state")
            .iter()
            .filter(|event| event["call_id"] == "write-once" && event["state"] == "completed")
            .count(),
        1
    );
}

/// A hot switch adopts a run that a job notice started. The new worker must not queue that same
/// notice again: the run would end early for it, and nothing would start the next one.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_adopted_notification_turn_is_not_queued_again() {
    let f = Fixture::new();
    let test_provider = || ProviderEntry {
        id: "test".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec!["one".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    };
    let old = &f.service;
    old.registry.register(test_provider());
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let armed = Arc::new(AtomicBool::new(false));
    let (weak, armed_tool) = (Arc::downgrade(old), armed.clone());
    old.registry.agy_mcp().set_hot_deployer(move |sid, _| {
        let (weak, armed) = (weak.clone(), armed_tool.clone());
        Box::pin(async move {
            weak.upgrade().unwrap().hot_arm_session(&sid, 47).await?;
            armed.store(true, Ordering::Release);
            Ok(json!({"ok":true,"status":"queued","deploy_id":47}))
        })
    });
    let workspace = f._dir.path().join("notice-hot-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = old
        .session_create(
            &f.admin,
            command(
                "notice-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "baseline_tier":"low",
                    "features_override":{"tool_surface_mode":"classic_tools","enable_rationale":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("deploy-once"),
            name: "deploy_hot".into(),
            input: json!({"release_dir": f._dir.path()}),
        }],
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("write-after"),
            name: "write".into(),
            input: json!({"path":"after.txt", "content":"after cutover"}),
        }],
        vec![ModelEvent::TextDelta { text: "finished the work".into() }],
    ]);
    let payload = json!({"job_id":"hit","job_kind":"daemon","status":"succeeded","summary":"hit finished"}).to_string();
    old.store.enqueue_job_notification("notif-daemon-hit", &sid, "daemon", &payload, auth::now_ms()).unwrap();
    let runner = old.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    runner.jobs.wake_notifications();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !armed.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the notice did not start a run");
    let manifest = old.hot_fence_manifest(47, &crate::HotWriteGate::default()).await.unwrap();
    old.hot_commit_detach(47, &manifest).await.unwrap();

    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(test_provider());
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let new = Arc::new(RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    ));
    f.restarts.lock().unwrap().push(new.clone());
    new.hot_bind_manifest(&manifest).await.unwrap();
    new.hot_attach_after_go(&manifest).await.unwrap();
    // Let the new worker look at the undelivered notice while the adopted run is still parked.
    tokio::time::sleep(Duration::from_millis(300)).await;
    new.hot_resume_native(47, Some(&sid), Some("switched")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the adopted run did not finish");
    let finished = f.events(&sid, "run.finished");
    assert_ne!(finished[0]["reason"], "batch_boundary", "{finished:?}");
    assert_eq!(finished[0]["pending_input_ids"], json!([]));
    assert_eq!(f.model.requests.lock().unwrap().len(), 3, "the adopted run stopped before its work was done");
    assert!(old.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());

    // The receipt is released with the run: a later notice still gets its turn.
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "saw the next one".into() }]);
    new.store.enqueue_job_notification("notif-daemon-next", &sid, "daemon", &payload, auth::now_ms()).unwrap();
    let runner = new.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    runner.jobs.wake_notifications();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a later notice did not start a run");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_persistent_success_queues_exactly_one_fresh_turn() {
    exercise_persistent_hot_verdict(true).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_persistent_failed_switch_resumes_original_turn_with_no_cue() {
    exercise_persistent_hot_verdict(false).await;
}

async fn exercise_persistent_hot_verdict(switched: bool) {
    let f = Fixture::new();
    let model_id = harness_providers::chatgpt::persistent::MODEL;
    let provider = || ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model_id.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    };
    let old = &f.service;
    old.registry.register(provider());
    old.registry.chatgpt.set_test_account("persistent-owner");
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let queued = Arc::new(AtomicBool::new(false));
    let queued_tool = queued.clone();
    let model = f.model.clone();
    let weak = Arc::downgrade(old);
    old.registry.agy_mcp().set_hot_deployer(move |sid, _| {
        let (weak, queued, model) = (weak.clone(), queued_tool.clone(), model.clone());
        Box::pin(async move {
            let service = weak.upgrade().unwrap();
            let run = model.requests.lock().unwrap()[0].run_id.clone();
            service.registry.chatgpt.pin_test_persistent_run(run.as_str());
            service.hot_arm_session(&sid, 59).await?;
            queued.store(true, Ordering::Release);
            Ok(json!({"ok":true,"status":"queued","deploy_id":59}))
        })
    });
    let workspace = f._dir.path().join("persistent-hot-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = old
        .session_create(
            &f.admin,
            command(
                "persistent-hot-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "thinking":"persistent",
                    "explicit_model":format!("chatgpt/{model_id}"),
                    "features_override":{"tool_surface_mode":"classic_tools","enable_prefetch":false,
                        "enable_rationale":false,"enable_turn_quota":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().extend([
        vec![
            ModelEvent::ToolCall {
                call_id: CallId::new("persistent-write"),
                name: "write".into(),
                input: json!({"path":"written.txt","content":"exactly once"}),
            },
            ModelEvent::ToolCall {
                call_id: CallId::new("persistent-deploy"),
                name: "deploy_hot".into(),
                input: json!({"release_dir":f._dir.path()}),
            },
        ],
        vec![ModelEvent::TextDelta { text: "done".into() }],
    ]);
    old.turn_send(
        &f.admin,
        command(
            "persistent-hot-send",
            json!({
                "session_id":sid,"content":[{"type":"text","text":"write and deploy"}],"skip_prefetch":true
            }),
        ),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !queued.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let gate = crate::HotWriteGate::default();
    let manifest = old.hot_fence_manifest(59, &gate).await.unwrap();
    let packed: Value = serde_json::from_slice(&manifest).unwrap();
    assert!(packed["native_turns"][0]["persistent"].is_object());
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    old.hot_commit_detach(59, &manifest).await.unwrap();
    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(provider());
    registry.chatgpt.set_test_account("persistent-owner");
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    registry.agy_mcp().set_hot_deployer(|_, _| Box::pin(async { Err("must not replay deploy".into()) }));
    let new = Arc::new(RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    ));
    f.restarts.lock().unwrap().push(new.clone());
    new.hot_bind_manifest(&manifest).await.unwrap();
    new.hot_attach_after_go(&manifest).await.unwrap();
    // Production GO primes the genuine native route; keep this acceptance offline.
    new.registry.register(provider());
    assert_eq!(f.model.requests.lock().unwrap().len(), 1, "no request until the keeper verdict");
    let line =
        if switched { "[部署 59] 已切换到 next。" } else { "[部署 59] 未切换：candidate refused。" };
    new.hot_resume_native(59, Some(&sid), Some(line)).await.unwrap();
    new.hot_resume_native(59, Some(&sid), Some(line)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < if switched { 2 } else { 1 } {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "no terminal result: {:?}, pending: {:?}",
            f.events(&sid, "run.finished"),
            old.store
                .list_undelivered_job_notifications(Some(&sid))
                .unwrap()
                .iter()
                .map(|r| r.kind.clone())
                .collect::<Vec<_>>()
        )
    });
    let reqs = f.model.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2, "exactly one next request");
    assert_eq!(reqs[0].thinking, ThinkingLevel::Persistent);
    assert_eq!(reqs[1].thinking, ThinkingLevel::Persistent);
    assert_eq!(reqs[0].run_id != reqs[1].run_id, switched);
    let next = serde_json::to_string(&reqs[1].messages).unwrap();
    assert_eq!(next.contains("不要重跑已执行的工具"), switched);
    assert_eq!(
        f.events(&sid, "tool.state")
            .iter()
            .filter(|e| e["call_id"] == "persistent-write" && e["state"] == "completed")
            .count(),
        1
    );
    assert_eq!(std::fs::read_to_string(workspace.join("written.txt")).unwrap(), "exactly once");
}

/// A deploy.continue cue that is woken before its source terminal is durable must still be
/// delivered once the terminal lands, even when nothing wakes the worker again.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_continue_retries_when_terminal_not_yet_durable() {
    let f = Fixture::new();
    let model_id = harness_providers::chatgpt::persistent::MODEL;
    let svc = &f.service;
    svc.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model_id.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    svc.registry.chatgpt.set_test_account("persistent-owner");
    let workspace = f._dir.path().join("late-terminal-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = svc
        .session_create(
            &f.admin,
            command(
                "late-terminal-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "thinking":"persistent",
                    "explicit_model":format!("chatgpt/{model_id}"),
                    "features_override":{"tool_surface_mode":"classic_tools","enable_prefetch":false,
                        "enable_rationale":false,"enable_turn_quota":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "continued".into() }]);
    let run = "run_late_terminal";
    let notification = format!("deploy.continue:{run}");
    let payload = json!({"job_id":notification,"job_kind":"deploy.continue","status":"ready",
        "summary":"[deploy] continue","source_run":run,"account":svc.registry.chatgpt.current_account_key()});
    svc.store
        .enqueue_job_notification(&notification, &sid, "deploy.continue", &payload.to_string(), auth::now_ms())
        .unwrap();
    let runner = svc.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    runner.jobs.wake_notifications();
    // The first worker round sees no durable terminal and must not drop the cue.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(svc.store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 1);
    append_observed_event(
        &svc.dispatcher,
        &sid,
        "run.finished",
        Some(run),
        json!({"status":"succeeded","reason":"hot_deploy_continued"}),
        None,
        auth::now_ms(),
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.started").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deploy.continue was never retried after its terminal became durable");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !svc.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deploy.continue stayed undelivered");
}

/// A deploy.continue cue whose source run ended as batch_boundary (hot deploy lost the race with a
/// busy actor) must still open a turn rather than be marked delivered without one.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_continue_opens_turn_after_batch_boundary_terminal() {
    let f = Fixture::new();
    let model_id = harness_providers::chatgpt::persistent::MODEL;
    let svc = &f.service;
    svc.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model_id.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    svc.registry.chatgpt.set_test_account("persistent-owner");
    let workspace = f._dir.path().join("batch-boundary-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = svc
        .session_create(
            &f.admin,
            command(
                "batch-boundary-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "thinking":"persistent",
                    "explicit_model":format!("chatgpt/{model_id}"),
                    "features_override":{"tool_surface_mode":"classic_tools","enable_prefetch":false,
                        "enable_rationale":false,"enable_turn_quota":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "continued".into() }]);
    let run = "run_batch_boundary";
    let notification = format!("deploy.continue:{run}");
    let payload = json!({"job_id":notification,"job_kind":"deploy.continue","status":"ready",
        "summary":"[deploy] continue","source_run":run,"account":svc.registry.chatgpt.current_account_key()});
    svc.store
        .enqueue_job_notification(&notification, &sid, "deploy.continue", &payload.to_string(), auth::now_ms())
        .unwrap();
    let runner = svc.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    runner.jobs.wake_notifications();
    // The first worker round sees no durable terminal and must not drop the cue.
    tokio::time::sleep(Duration::from_millis(100)).await;
    append_observed_event(
        &svc.dispatcher,
        &sid,
        "run.finished",
        Some(run),
        json!({"status":"succeeded","reason":"batch_boundary"}),
        None,
        auth::now_ms(),
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.events(&sid, "run.started").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deploy.continue marked delivered without opening a turn");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !svc.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deploy.continue stayed undelivered");
}

#[test]
fn resume_cue_retry_backs_off_one_two_four_capped_at_thirty_seconds() {
    let secs: Vec<u64> = (0..8).map(|n| job_notifications::backoff(n, 1_000, 30_000).as_secs()).collect();
    assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30, 30]);
}
