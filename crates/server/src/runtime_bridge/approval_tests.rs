//! A question to the user: what it shows, when it ends, and how long an answer holds.

use super::test_support::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_deadline_matches_event_and_cancellation_is_retained() {
    let now_ms = auth::now_ms();
    let clock = Arc::new(harness_types::ManualClock::new(now_ms));
    let f = Fixture::with_clock(clock.clone());
    let sid = f.create();
    let (pid, rx, deadline) = f.service.permissions.request_permission(&sid, "call", "write", json!(["a"])).unwrap();
    let expires = f.events(&sid, "permission.requested")[0]["expires_at_ms"].as_i64().unwrap();
    assert_eq!(expires, now_ms + 300_000);
    assert_eq!(
        deadline.saturating_duration_since(harness_runtime::clock_util::now(clock.as_ref())),
        Duration::from_secs(300),
    );
    f.service.permissions.reply(&f.admin, &pid, PermissionDecisionKind::Once).unwrap();
    assert_eq!(rx.await.unwrap(), PermissionDecisionKind::Once);
    let (pid, rx, _) = f.service.permissions.request_permission(&sid, "expired", "write", json!([])).unwrap();
    clock.advance_ms(300_000);
    let reply = f.service.permissions.reply(&f.admin, &pid, PermissionDecisionKind::Always).unwrap();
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
    let runner = Arc::new(runner);
    let waiting_runner = Arc::clone(&runner);
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let task = tokio::spawn(async move {
        waiting_runner
            .execute(CallId::new("waiting"), "write".into(), json!({"path":"cancelled.txt","content":"no"}), token)
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "permission.requested").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap();
    assert!(result.is_error);
    assert!(result.output.contains("CANCELLED"));

    let task = tokio::spawn(async move {
        runner
            .execute(
                CallId::new("timeout"),
                "write".into(),
                json!({"path":"expired.txt","content":"no"}),
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "permission.requested").len() < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    clock.advance_ms(300_000);
    let result = tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap();
    assert!(result.is_error);
    assert!(result.output.contains("PERMISSION_DENIED"));
    assert_eq!(f.events(&sid, "permission.resolved").last().unwrap()["reason"], "timeout");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_always_rule_is_rejected_without_resolving_or_broadening() {
    let f = Fixture::new();
    let sid = f.create();
    let (pid, mut rx, _) = f.service.permissions.request_permission(&sid, "call", "write", json!(["a"])).unwrap();
    for (id, rule) in
        [("resources", json!({"resources":["a"]})), ("expires", json!({"expires_at_ms":auth::now_ms()+5000}))]
    {
        let err = f
            .service
            .permission_reply(&f.admin, command(id, json!({"permission_id":pid,"decision":"always","rule":rule})))
            .unwrap_err();
        assert_eq!(err.code, -32019);
        assert!(!f.service.permissions.has_always_rule(&sid, "write"));
        assert!(matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    }
    f.service.permissions.reply(&f.admin, &pid, PermissionDecisionKind::Reject).unwrap();
}

/// No keeper socket or real model: run the same fence/bind/GO calls as the keeper.
#[harness_fixture_test::test]
async fn hot_handoff_preserves_only_session_always_approval() {
    let f = Fixture::new();
    let old = &f.service;
    let sid = f.create();
    let other = old
        .session_create(&f.admin, command("always-other-session", json!({"workspace_id":"isolated"})))
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(sid, other);
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let (permission, accepted, _) =
        old.permissions.request_permission(&sid, "original", "bash", json!(["echo HOT_ALWAYS_OK"])).unwrap();
    old.permission_reply(
        &f.admin,
        command(
            "grant-always",
            json!({
                "permission_id": permission, "decision": "always"
            }),
        ),
    )
    .unwrap();
    assert_eq!(accepted.await.unwrap(), PermissionDecisionKind::Always);

    let manifest = old.hot_fence_manifest(77, &crate::HotWriteGate::default()).await.unwrap();
    let mut legacy: Value = serde_json::from_slice(&manifest).unwrap();
    legacy.as_object_mut().unwrap().remove("always_rules").unwrap();
    RuntimeService::hot_validate_manifest(&serde_json::to_vec(&legacy).unwrap()).unwrap();
    old.hot_commit_detach(77, &manifest).await.unwrap();

    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let next = Arc::new(RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    ));
    f.restarts.lock().unwrap().push(next.clone());
    next.hot_bind_manifest(&manifest).await.unwrap();
    next.hot_attach_after_go(&manifest).await.unwrap();

    let runner = |service: &RuntimeService, session: &str, policy: &str| {
        SessionToolRunner::new(
            session.into(),
            "isolated".into(),
            service.resolve_workspace_path("isolated").unwrap(),
            service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures::vanilla_classic())),
            Arc::new(Mutex::new(policy.into())),
            service.dispatcher.clone(),
            service.permissions.clone(),
        )
    };
    let bash = json!({"cmd":"echo HOT_ALWAYS_OK","rationale":"Run the approved local fixture command."});
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        runner(&next, &sid, "default").execute(
            CallId::new("after-hot"),
            "bash".into(),
            bash.clone(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("hot adopter asked again instead of running the approved command");
    assert!(!result.is_error && result.output.contains("HOT_ALWAYS_OK"), "{}", result.output);
    assert_eq!(f.events(&sid, "permission.requested").len(), 1);

    let result = runner(&next, &other, "deny_unapproved")
        .execute(CallId::new("other-session"), "bash".into(), bash.clone(), CancellationToken::new())
        .await;
    assert!(result.is_error && result.output.contains("PERMISSION_DENIED"), "{}", result.output);
    let result = runner(&next, &sid, "deny_unapproved")
        .execute(
            CallId::new("other-action"),
            "write".into(),
            json!({"path":"blocked.txt","content":"no","rationale":"Exercise the action scope of approval."}),
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_error && result.output.contains("PERMISSION_DENIED"), "{}", result.output);

    // A cold restart keeps the rule now: it is persisted, but still scoped to its session and action.
    let cold = f.restart();
    let result = runner(&cold, &sid, "deny_unapproved")
        .execute(CallId::new("after-cold"), "bash".into(), bash.clone(), CancellationToken::new())
        .await;
    assert!(!result.is_error && result.output.contains("HOT_ALWAYS_OK"), "{}", result.output);
    let result = runner(&cold, &other, "deny_unapproved")
        .execute(CallId::new("after-cold-other"), "bash".into(), bash, CancellationToken::new())
        .await;
    assert!(result.is_error && result.output.contains("PERMISSION_DENIED"), "{}", result.output);
}

#[test]
fn permission_preview_shows_the_real_change_and_says_when_it_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let before = "one\ntwo\nthree\n";
    std::fs::write(ws.join("a.txt"), before).unwrap();
    let rev = harness_tools::files::compute_blake3(before.as_bytes()).1;
    let shown = |tool: &str, input: Value| tool_permission_preview(ws, tool, &input).as_str().unwrap().to_owned();
    // 版本过期时算不出差异，也要看得到模型想改什么 / A stale edit still shows what was asked for.
    for rev in [rev.as_str(), "deadbeef"] {
        let diff = shown(
            "h.edit",
            json!({"path":"a.txt","expected_rev":rev,"edits":[{"start":2,"end":2,"old_anchor":"two","new_text":"TWO"}]}),
        );
        assert!(diff.contains("-two\n+TWO"), "{diff}");
    }
    let diff = shown("write", json!({"path":"a.txt","content":"one\nthree\n"}));
    assert!(diff.contains("-two\n") && !diff.contains("+one"), "{diff}");
    assert!(shown("daemon_stop", json!({"id":"dev-server"})).contains("dev-server"));
    assert!(
        shown("bash", json!({"cmd":"x".repeat(20_000)})).ends_with("（预览已截断：共 20000 字，只显示前 12000 字）")
    );
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), before);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_permission_request_includes_file_path_and_bounded_preview() {
    let f = Fixture::new();
    let sid = f.create();
    let details =
        tool_permission_preview(Path::new("."), "write", &json!({"path":"preview.txt","content":"hello preview"}));
    let (id, _rx, _deadline) = f
        .service
        .permissions
        .request_permission_details(&sid, "r2-call", "write", json!(["preview.txt"]), details)
        .unwrap();
    let event = &f.events(&sid, "permission.requested")[0];
    assert_eq!(event["resources"][0], "preview.txt");
    assert_eq!(event["preview"], "hello preview");
    f.service.permissions.reply(&f.admin, &id, PermissionDecisionKind::Once).unwrap();
    assert_eq!(f.events(&sid, "permission.resolved").len(), 1);
}
