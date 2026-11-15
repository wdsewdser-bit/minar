use super::*;
use harness_providers::{BoxFuture as ProviderFuture, ModelStream as ProviderStream};
use harness_store::StoreConfig;
use harness_types::WireRequest;
use std::collections::VecDeque;

#[derive(Default)]
struct Model {
    requests: Mutex<Vec<PreparedRequest>>,
    scripts: Mutex<VecDeque<Vec<ModelEvent>>>,
}
impl RequestProvider for Model {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::default()
    }
    fn prepare(&self, request: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(WireRequest {
            request_key: request.run_id.to_string(),
            provider_id: request.provider_id,
            model_id: request.model_id,
            wire_hash: "test".into(),
            payload: json!({}),
        })
    }
    fn start(
        &self,
        _: WireRequest,
        _: CancellationToken,
    ) -> ProviderFuture<std::result::Result<ProviderStream, ProviderError>> {
        let mut events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        events.push(ModelEvent::Finished {
            finish_reason: "stop".into(),
            native_finish_reason: None,
        });
        Box::pin(async move {
            Ok(Box::pin(futures_util::stream::iter(events.into_iter().map(Ok))) as ProviderStream)
        })
    }
}
struct Fixture {
    _dir: tempfile::TempDir,
    service: Arc<RuntimeService>,
    model: Arc<Model>,
    admin: Device,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::new(dir.path().join("data"));
        config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
        let store = Store::open(config).unwrap();
        let dispatcher = Dispatcher::new(store.clone()).unwrap();
        let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
        let model = Arc::new(Model::default());
        registry.register(ProviderEntry {
            id: "test".into(),
            kind: "anthropic".into(),
            base_url: "".into(),
            models: vec!["one".into(), "two".into()],
            has_key: true,
            provider: Some(model.clone()),
        });
        let bindings = [Tier::Low, Tier::Med, Tier::High, Tier::XHigh]
            .into_iter()
            .map(|tier| TierBindingInfo {
                tier,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("test"),
                    model_id: "one".into(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            })
            .collect();
        let service = Arc::new(RuntimeService::new(store, dispatcher, registry, bindings).unwrap());
        let auth = auth::Auth::new(service.store.clone());
        let key = auth::load_or_create_key(&dir.path().join("auth")).unwrap();
        auth.bootstrap(&key, auth::now_ms()).unwrap();
        let admin = auth.by_token(&key, auth::now_ms()).unwrap();
        Self {
            _dir: dir,
            service,
            model,
            admin,
        }
    }
    fn create(&self) -> String {
        self.service
            .session_create(
                &self.admin,
                command("create", json!({"workspace_id": "isolated"})),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    fn restart(&self) -> Arc<RuntimeService> {
        Arc::new(
            RuntimeService::new(
                self.service.store.clone(),
                self.service.dispatcher.clone(),
                self.service.registry.clone(),
                self.service.default_bindings.lock().unwrap().clone(),
            )
            .unwrap(),
        )
    }
    fn events(&self, sid: &str, kind: &str) -> Vec<Value> {
        self.service
            .store
            .read_with(|c| {
                let mut q = c.prepare(
                    "SELECT payload_json FROM event WHERE stream_id=?1 AND type=?2 ORDER BY seq",
                )?;
                let rows = q.query_map((sid, kind), |r| r.get::<_, String>(0))?;
                Ok(rows
                    .map(|r| serde_json::from_str(&r.unwrap()).unwrap())
                    .collect())
            })
            .unwrap()
    }
    fn seq(&self, sid: &str) -> String {
        self.service
            .store
            .read_with(|c| {
                Ok(
                    c.query_row("SELECT last_seq FROM stream WHERE id=?1", [sid], |r| {
                        r.get::<_, i64>(0)
                    })?,
                )
            })
            .unwrap()
            .to_string()
    }
    async fn finalized(&self, sid: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(event) = self.events(sid, "message.finalized").last() {
                    break event.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    }
}
fn command(id: &str, mut value: Value) -> Value {
    value["command"] = json!({"id": id, "created_at_ms": auth::now_ms()});
    value
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_restore_has_one_actor_and_unique_run_ids() {
    let f = Fixture::new();
    let sid = f.create();
    append_internal_event(
        &f.service.dispatcher,
        &sid,
        "run.started",
        Some(&format!("{sid}-run-8")),
        json!({}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    let restored = f.restart();
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut jobs = Vec::new();
    for _ in 0..8 {
        let service = restored.clone();
        let sid = sid.clone();
        let barrier = barrier.clone();
        jobs.push(tokio::task::spawn_blocking(move || {
            barrier.wait();
            service.ensure_session(&sid).unwrap()
        }));
    }
    let mut turns = Vec::new();
    for job in jobs {
        let handle = job.await.unwrap();
        turns.push(tokio::spawn(async move {
            handle
                .submit_turn(TurnRequest::new("hello"))
                .await
                .unwrap()
                .run_id
                .to_string()
        }));
    }
    let mut ids = BTreeSet::new();
    for turn in turns {
        assert!(ids.insert(turn.await.unwrap()));
    }
    assert_eq!(ids.len(), 8);
    for n in 9..17 {
        assert!(ids.contains(&format!("{sid}-run-{n}")));
    }
    assert_eq!(restored.sessions.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_and_thinking_persist_validate_and_restore() {
    let f = Fixture::new();
    let sid = f.create();
    let seq = f.seq(&sid);
    let bad = f
        .service
        .session_update(
            &f.admin,
            command(
                "bad-model",
                json!({"session_id":sid,
        "expected_seq":seq, "patch":{"explicit_model":"not-enabled"}}),
            ),
        )
        .await;
    assert!(bad.is_err());
    assert_eq!(f.seq(&sid), seq);
    f.service
        .session_update(
            &f.admin,
            command(
                "selection",
                json!({"session_id":sid,
        "expected_seq":seq, "patch":{"explicit_model":"test/two", "thinking":"high"}}),
            ),
        )
        .await
        .unwrap();
    let restored = f.restart();
    restored
        .ensure_session(&sid)
        .unwrap()
        .submit_turn(TurnRequest::new("restored"))
        .await
        .unwrap();
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().model_id, "two");
    assert_eq!(requests.last().unwrap().thinking, ThinkingLevel::High);
    drop(requests);
    let created = f
        .service
        .session_create(
            &f.admin,
            command(
                "explicit-create",
                json!({
        "workspace_id":"another", "explicit_model":"test/two", "thinking":"low"}),
            ),
        )
        .unwrap();
    let sid2 = created["session_id"].as_str().unwrap();
    f.restart()
        .ensure_session(sid2)
        .unwrap()
        .submit_turn(TurnRequest::new("restored creation"))
        .await
        .unwrap();
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().model_id, "two");
    assert_eq!(requests.last().unwrap().thinking, ThinkingLevel::Low);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier_set_on_other_tier_keeps_session_explicit_selection() {
    let f = Fixture::new();
    let sid = f.create();
    let seq = f.seq(&sid);
    f.service
        .session_update(
            &f.admin,
            command(
                "sel",
                json!({"session_id":sid, "expected_seq":seq,
                    "patch":{"explicit_model":"test/two", "thinking":"high"}}),
            ),
        )
        .await
        .unwrap();
    let handle = f.service.ensure_session(&sid).unwrap();
    // 改绑无关的 low 档 / rebind the unrelated low tier
    f.service
        .tier_set(
            &f.admin,
            command(
                "rebind-low",
                json!({"scope":"machine", "tier":"low",
                    "primary":{"provider_id":"test","model_id":"one","default_thinking":"low"}}),
            ),
        )
        .await
        .unwrap();
    f.service
        .ensure_session(&sid)
        .unwrap()
        .submit_turn(TurnRequest::new("after rebind"))
        .await
        .unwrap();
    drop(handle);
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().model_id, "two");
    assert_eq!(requests.last().unwrap().thinking, ThinkingLevel::High);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actor_apply_failure_is_reported_and_next_access_recovers_settings() {
    let f = Fixture::new();
    let sid = f.create();
    f.service
        .ensure_session(&sid)
        .unwrap()
        .shutdown()
        .await
        .unwrap();
    let result = f
        .service
        .session_update(
            &f.admin,
            command(
                "closed-actor",
                json!({"session_id":sid,
        "expected_seq":f.seq(&sid), "patch":{"explicit_model":"test/two", "thinking":"high"}}),
            ),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(
        f.events(&sid, "error.recorded").last().unwrap()["scope"],
        "session.update.apply"
    );
    f.service
        .ensure_session(&sid)
        .unwrap()
        .submit_turn(TurnRequest::new("recovered"))
        .await
        .unwrap();
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().model_id, "two");
    assert_eq!(requests.last().unwrap().thinking, ThinkingLevel::High);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_deadline_matches_event_and_cancellation_is_retained() {
    let f = Fixture::new();
    let sid = f.create();
    let (pid, rx, deadline) = f
        .service
        .permissions
        .request_permission(&sid, "call", "write", json!(["a"]))
        .unwrap();
    let expires = f.events(&sid, "permission.requested")[0]["expires_at_ms"]
        .as_i64()
        .unwrap();
    assert!((expires - auth::now_ms() - 300_000).abs() < 1000);
    assert!(
        deadline.saturating_duration_since(tokio::time::Instant::now()) > Duration::from_secs(299)
    );
    f.service
        .permissions
        .reply(&f.admin, &pid, PermissionDecisionKind::Once)
        .unwrap();
    assert_eq!(rx.await.unwrap(), PermissionDecisionKind::Once);
    let (pid, rx, _) = f
        .service
        .permissions
        .request_permission(&sid, "expired", "write", json!([]))
        .unwrap();
    f.service
        .permissions
        .entries
        .lock()
        .unwrap()
        .get_mut(&pid)
        .unwrap()
        .expires_at_ms = auth::now_ms() - 1;
    let reply = f
        .service
        .permissions
        .reply(&f.admin, &pid, PermissionDecisionKind::Always)
        .unwrap();
    assert_eq!(reply["decision"], "reject");
    assert!(rx.await.is_err());
    assert!(!f.service.permissions.has_always_rule(&sid, "write"));

    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        f.service.resolve_workspace_path("isolated").unwrap(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::vanilla_classic())),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let task = tokio::spawn(async move {
        runner
            .execute(
                CallId::new("waiting"),
                "write".into(),
                json!({"path":"cancelled.txt","content":"no"}),
                token,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(&sid, "permission.requested").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_error);
    assert!(result.output.contains("CANCELLED"));
}

#[tokio::test]
async fn restricted_always_rule_is_rejected_without_resolving_or_broadening() {
    let f = Fixture::new();
    let sid = f.create();
    let (pid, mut rx, _) = f
        .service
        .permissions
        .request_permission(&sid, "call", "write", json!(["a"]))
        .unwrap();
    for (id, rule) in [
        ("resources", json!({"resources":["a"]})),
        ("expires", json!({"expires_at_ms":auth::now_ms()+5000})),
    ] {
        let err = f
            .service
            .permission_reply(
                &f.admin,
                command(
                    id,
                    json!({"permission_id":pid,"decision":"always","rule":rule}),
                ),
            )
            .unwrap_err();
        assert_eq!(err.code, -32007);
        assert!(!f.service.permissions.has_always_rule(&sid, "write"));
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
    f.service
        .permissions
        .reply(&f.admin, &pid, PermissionDecisionKind::Reject)
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_note_attributes_do_not_rollback_finalization() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text:
        r#"Answer<note kind="progress" status="completed">kept one</note><note kind="alien" status="whatever">kept two</note>"#.into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "notes",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"notes"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["text"], "Answer");
    assert_eq!(finalized["complete"], true);
    assert_eq!(
        finalized["note_attribute_diagnostics"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let notes = f.events(&sid, "note.recorded");
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0]["status"], "done");
    assert_eq!(notes[1]["kind"], "progress");
    assert_eq!(notes[0]["content"], "kept one");
    assert_eq!(notes[1]["content"], "kept two");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_finalization_records_error_and_explicit_terminal() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.store.write_with(|tx, _| { tx.execute_batch("CREATE TRIGGER reject_finalized BEFORE INSERT ON message WHEN NEW.role='assistant' BEGIN SELECT RAISE(ABORT,'injected finalization failure'); END;")?; Ok(()) }).unwrap();
    f.model
        .scripts
        .lock()
        .unwrap()
        .push_back(vec![ModelEvent::TextDelta {
            text: "kept answer".into(),
        }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "fail-finalize",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"fail"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["finish"], "error");
    assert_eq!(finalized["complete"], false);
    assert_eq!(finalized["text"], "kept answer");
    assert_eq!(
        f.events(&sid, "error.recorded").last().unwrap()["scope"],
        "message.finalize"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_disabled_skips_collection_and_large_files_are_bounded() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("small.txt"), "small").unwrap();
    std::fs::File::create(root.join("large.bin"))
        .unwrap()
        .set_len(256 * 1024 * 1024)
        .unwrap();
    let (files, _, _) = collect_prefetch_context(&f.service.store, &sid, &root);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "small.txt");
    for (features, skip) in [
        (HarnessFeatures::vanilla_classic(), false),
        (HarnessFeatures::ultra_saver(), true),
    ] {
        let result = collect_prefetch_bounded(
            &features,
            skip,
            f.service.store.clone(),
            sid.clone(),
            root.clone(),
            f.service.prefetch_slots.clone(),
        )
        .await;
        assert!(result.0.is_empty());
        assert!(result.1.is_empty());
        assert!(result.2.is_empty());
    }
    let permit = f
        .service
        .prefetch_slots
        .clone()
        .acquire_many_owned(2)
        .await
        .unwrap();
    let result = collect_prefetch_bounded(
        &HarnessFeatures::ultra_saver(),
        false,
        f.service.store.clone(),
        sid,
        root,
        f.service.prefetch_slots.clone(),
    )
    .await;
    assert!(result.0.is_empty());
    drop(permit);
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_cancel_kills_bash_process_tree_and_prevents_later_write() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    f.service
        .session_update(
            &f.admin,
            command(
                "allow-exec",
                json!({"session_id":sid,
        "expected_seq":f.seq(&sid), "patch":{"policy_id":"auto_approve"}}),
            ),
        )
        .await
        .unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("long-bash"), name: "bash".into(),
        input: json!({"shell":"power_shell", "cmd":"$PID | Out-File -Encoding ascii parent.pid; & powershell -NoProfile -NonInteractive -Command '$PID | Out-File -Encoding ascii child.pid; Start-Sleep -Seconds 4; Set-Content late.txt BAD'",
            "timeout_ms":60000, "rationale":"Test cancellation of the complete owning turn process tree"}),
    }]);
    let handle = f.service.ensure_session(&sid).unwrap();
    let turn_handle = handle.clone();
    let task = tokio::spawn(async move {
        turn_handle
            .submit_turn(TurnRequest::new("long bash"))
            .await
            .unwrap()
    });
    let (parent, child) = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let read_pid = |name| {
                std::fs::read_to_string(root.join(name))
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
            };
            if let (Some(parent), Some(child)) = (read_pid("parent.pid"), read_pid("child.pid")) {
                break (parent, child);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(harness_tools::is_process_alive(parent));
    assert!(harness_tools::is_process_alive(child));
    assert!(handle
        .cancel_run(RunId::new(format!("{sid}-run-1")))
        .await
        .unwrap());
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert!(!harness_tools::is_process_alive(parent));
    assert!(!harness_tools::is_process_alive(child));
    tokio::time::sleep(Duration::from_millis(4200)).await;
    assert!(!root.join("late.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_ultra_saver_publishes_spec_run_code_and_enforces_rationale() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("note.txt"), "SPEC_W12_CONTENT\n").unwrap();

    // 1. Missing rationale under ultra_saver -> MISSING_RATIONALE
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("rc-bad-rat"),
        name: "run_code".into(),
        input: json!({
            "code": "return (await h.read('note.txt')).content;"
        }),
    }]);
    // 2. Valid rationale -> reads real file via h.read
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("rc-good"),
        name: "run_code".into(),
        input: json!({
            "code": "return (await h.read('note.txt')).content;",
            "rationale": "Read note.txt via run_code h.read to verify real content"
        }),
    }]);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta {
        text: "done-us".into(),
    }]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "w12-us-1",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"run"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["text"], "done-us");

    let reqs = f.model.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty());
    for req in &reqs {
        assert_eq!(req.tools_schema["mode"], "compact_2");
        let tools = req.tools_schema["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "run_code");
        assert_eq!(tools[1]["name"], "effort");
    }
    let req_str = serde_json::to_string(&reqs).unwrap();
    assert!(req_str.contains("MISSING_RATIONALE"));
    assert!(req_str.contains("SPEC_W12_CONTENT"));

    // 3. Disable enable_rationale -> run_code without rationale succeeds
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root,
        f.service.store.clone(),
        Arc::new(Mutex::new({
            let mut feat = HarnessFeatures::ultra_saver();
            feat.enable_rationale = false;
            feat
        })),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let res = runner
        .execute(
            CallId::new("rc-norat"),
            "run_code".into(),
            json!({"code": "return 7 * 6;"}),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error, "expected ok without rationale, got: {}", res.output);
    let parsed: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(parsed["value"], 42);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_run_code_permission_denied_and_cancel() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = SessionToolRunner::new(
        sid,
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("deny_unapproved".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let res_denied = runner
        .execute(
            CallId::new("rc-deny"),
            "run_code".into(),
            json!({
                "code": "await h.write('blocked.txt', 'no'); return 'ok';",
                "rationale": "Attempt unapproved write inside run_code under deny_unapproved policy"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_denied.is_error);
    assert!(
        res_denied.output.contains("PERMISSION_DENIED"),
        "expected PERMISSION_DENIED, got: {}",
        res_denied.output
    );
    assert!(!root.join("blocked.txt").exists());

    // Cancellation during active run_code terminates cleanly
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_trigger.cancel();
    });
    let res_cancel = runner
        .execute(
            CallId::new("rc-cancel"),
            "run_code".into(),
            json!({
                "code": "await new Promise(() => {});",
                "rationale": "Verify cancellation aborts active run_code and kills node runner"
            }),
            cancel,
        )
        .await;
    assert!(res_cancel.is_error);
    assert!(
        res_cancel.output.contains("CANCELLED"),
        "expected CANCELLED, got: {}",
        res_cancel.output
    );
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_review_timeout_cancels_permission_wait_and_blocks_late_approval() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = Arc::new(SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    ));

    let runner_clone = Arc::clone(&runner);
    let exec_task = tokio::spawn(async move {
        runner_clone
            .execute(
                CallId::new("rc-perm-timeout"),
                "run_code".into(),
                json!({
                    "code": "await h.write('late-approved.txt', 'must-not-exist'); return 'done';",
                    "timeout_ms": 400,
                    "rationale": "Test overall timeout cancelling pending permission before late approval"
                }),
                CancellationToken::new(),
            )
            .await
    });

    // Wait for permission.requested event
    let perm_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let evts = f.events(&sid, "permission.requested");
            if let Some(last) = evts.last() {
                if last["call_id"] == "rc-perm-timeout" {
                    break last["permission_id"].as_str().unwrap().to_owned();
                }
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    // Wait past overall timeout_ms (400ms), then approve
    tokio::time::sleep(Duration::from_millis(600)).await;
    let reply_res = f
        .service
        .permissions
        .reply(&f.admin, &perm_id, PermissionDecisionKind::Once)
        .unwrap();
    assert_eq!(reply_res["status"], "already_resolved");

    let res = exec_task.await.unwrap();
    assert!(res.is_error);
    assert!(
        res.output.contains("TIMEOUT") || res.output.contains("CANCELLED"),
        "expected TIMEOUT/CANCELLED, got: {}",
        res.output
    );
    assert!(!root.join("late-approved.txt").exists());
    assert_eq!(res.applied_file_changes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_review_unawaited_write_drained_on_approve_reject_and_timeout() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = Arc::new(SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    ));

    // 1. Approve -> unawaited h.write('a.txt', 'x') completes and is counted in applied_file_changes
    let r1 = Arc::clone(&runner);
    let t1 = tokio::spawn(async move {
        r1.execute(
            CallId::new("rc-unawaited-approve"),
            "run_code".into(),
            json!({
                "code": "h.write('a.txt', 'x'); return 'done';",
                "rationale": "Test unawaited h.write drains and lands when approved"
            }),
            CancellationToken::new(),
        )
        .await
    });
    let perm1 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(e) = f
                .events(&sid, "permission.requested")
                .into_iter()
                .find(|e| e["call_id"] == "rc-unawaited-approve")
            {
                break e["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    f.service
        .permissions
        .reply(&f.admin, &perm1, PermissionDecisionKind::Once)
        .unwrap();
    let res1 = t1.await.unwrap();
    assert!(!res1.is_error, "expected ok on approve, got: {}", res1.output);
    assert_eq!(res1.applied_file_changes, 1);
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "x");
    let v1: Value = serde_json::from_str(&res1.output).unwrap();
    assert_eq!(v1["value"], "done");
    assert_eq!(v1["applied_changes"].as_array().unwrap().len(), 1);

    // 2. Reject -> unawaited h.write('b.txt', 'x') does not write and returns error
    let r2 = Arc::clone(&runner);
    let t2 = tokio::spawn(async move {
        r2.execute(
            CallId::new("rc-unawaited-reject"),
            "run_code".into(),
            json!({
                "code": "h.write('b.txt', 'x'); return 'done';",
                "rationale": "Test unawaited h.write returns error and does not write when rejected"
            }),
            CancellationToken::new(),
        )
        .await
    });
    let perm2 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(e) = f
                .events(&sid, "permission.requested")
                .into_iter()
                .find(|e| e["call_id"] == "rc-unawaited-reject")
            {
                break e["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    f.service
        .permissions
        .reply(&f.admin, &perm2, PermissionDecisionKind::Reject)
        .unwrap();
    let res2 = t2.await.unwrap();
    assert!(res2.is_error);
    assert_eq!(res2.applied_file_changes, 0);
    assert!(!root.join("b.txt").exists());
    let v2: Value = serde_json::from_str(&res2.output).unwrap();
    assert_eq!(v2["error"]["code"], "PERMISSION_DENIED");

    // 3. Timeout -> unawaited h.write('c.txt', 'x') times out and late approval does not write
    let r3 = Arc::clone(&runner);
    let t3 = tokio::spawn(async move {
        r3.execute(
            CallId::new("rc-unawaited-timeout"),
            "run_code".into(),
            json!({
                "code": "h.write('c.txt', 'x'); return 'done';",
                "timeout_ms": 400,
                "rationale": "Test unawaited h.write cancels on overall timeout and late approval does not write"
            }),
            CancellationToken::new(),
        )
        .await
    });
    let perm3 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(e) = f
                .events(&sid, "permission.requested")
                .into_iter()
                .find(|e| e["call_id"] == "rc-unawaited-timeout")
            {
                break e["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    let _ = f
        .service
        .permissions
        .reply(&f.admin, &perm3, PermissionDecisionKind::Once);
    let res3 = t3.await.unwrap();
    assert!(res3.is_error);
    assert_eq!(res3.applied_file_changes, 0);
    assert!(!root.join("c.txt").exists());
    assert!(res3.output.contains("TIMEOUT"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_review_failure_preserves_batch_report_preflight_and_structured_error_detail() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("note.txt"), "line1\nold\nline3\n").unwrap();

    let runner = SessionToolRunner::new(
        sid,
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    // 1. Uncaught STALE_REVISION edit -> structured JSON output has code, message, and detail.slice
    let res_stale = runner
        .execute(
            CallId::new("rc-stale"),
            "run_code".into(),
            json!({
                "code": "return await h.edit('note.txt', [{ start: 2, end: 2, old_anchor: 'old', new_text: 'new' }], { expected_rev: '00000000' });",
                "rationale": "Trigger uncaught STALE_REVISION and verify detail.slice reaches model"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_stale.is_error);
    let v_stale: Value = serde_json::from_str(&res_stale.output)
        .unwrap_or_else(|e| panic!("expected JSON output, got {}: {e}", res_stale.output));
    assert_eq!(v_stale["ok"], false);
    assert_eq!(v_stale["error"]["code"], "STALE_REVISION");
    assert!(
        v_stale["error"]["detail"]["slice"].is_string()
            || v_stale["error"]["detail"]["slice"].is_object()
            || !v_stale["error"]["detail"]["slice"].is_null(),
        "expected detail.slice in output, got: {v_stale}"
    );
    let stale_str = serde_json::to_string(&v_stale["error"]["detail"]).unwrap();
    assert!(stale_str.contains("line1") || stale_str.contains("old"), "detail={stale_str}");

    // 2. Script exception after writing broken.mjs -> preserves applied_file_changes, preflight Failed, and PREFLIGHT_FAILED_NO_SQUASH
    let res_broken = runner
        .execute(
            CallId::new("rc-broken-throw"),
            "run_code".into(),
            json!({
                "code": "await h.write('broken.mjs', 'const = ;'); throw new Error('after-write');",
                "rationale": "Verify failed script preserves batch report and PREFLIGHT_FAILED_NO_SQUASH"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_broken.is_error);
    assert_eq!(res_broken.applied_file_changes, 1);
    assert_eq!(res_broken.preflight_status, Some(PreflightCompileStatus::Failed));
    assert!(root.join("broken.mjs").exists());
    let v_broken: Value = serde_json::from_str(&res_broken.output).unwrap();
    assert_eq!(v_broken["ok"], false);
    assert_eq!(v_broken["applied_writes_retained"], true);
    assert_eq!(v_broken["applied_changes"].as_array().unwrap().len(), 1);
    assert_eq!(v_broken["rejection_code"], "PREFLIGHT_FAILED_NO_SQUASH");
    assert_eq!(v_broken["preflight"]["status"], "failed");
    assert!(!v_broken["diagnostics"].as_array().unwrap().is_empty());

    // 3. Runner crash after writing kept.mjs -> RUNNER_CRASHED still reports applied_file_changes=1 and preflight Passed
    let res_crash = runner
        .execute(
            CallId::new("rc-crash-after-write"),
            "run_code".into(),
            json!({
                "code": "await h.write('kept.mjs', 'export const n = 1;'); queueMicrotask(() => { throw new Error('crash'); }); await new Promise(() => {});",
                "rationale": "Verify runner crash preserves BatchReport applied_file_changes and preflight"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_crash.is_error);
    assert_eq!(res_crash.applied_file_changes, 1);
    assert_eq!(res_crash.preflight_status, Some(PreflightCompileStatus::Passed));
    assert!(root.join("kept.mjs").exists());
    let v_crash: Value = serde_json::from_str(&res_crash.output).unwrap();
    assert_eq!(v_crash["ok"], false);
    assert_eq!(v_crash["error"]["code"], "RUNNER_CRASHED");
    assert_eq!(v_crash["applied_writes_retained"], true);
    assert_eq!(v_crash["applied_changes"].as_array().unwrap().len(), 1);
    assert_eq!(v_crash["preflight"]["status"], "passed");
}
