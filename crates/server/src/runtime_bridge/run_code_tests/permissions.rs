//! A script asks for a permission, waits for it, and is stopped while it waits.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_reports_a_denied_permission_and_a_cancel() {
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
    assert!(res_denied.output.contains("PERMISSION_DENIED"), "expected PERMISSION_DENIED, got: {}", res_denied.output);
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
    assert!(res_cancel.output.contains("CANCELLED"), "expected CANCELLED, got: {}", res_cancel.output);
}

/// Runs code that never ends by itself. Its time has to be long enough to get as far as the point of the test, and that
/// depends on the machine: the time doubles until `reached` says so.
async fn run_into_timeout(
    runner: &SessionToolRunner,
    code: &str,
    reached: impl Fn(&CallId) -> bool,
) -> (CallId, ToolExecResult) {
    let mut timeout_ms = 400;
    loop {
        let call_id = CallId::new(format!("rc-timeout-{timeout_ms}"));
        let args = json!({ "code": code, "timeout_ms": timeout_ms, "rationale": "Run into the time limit" });
        let result = runner.execute(call_id.clone(), "run_code".into(), args, CancellationToken::new()).await;
        if reached(&call_id) {
            return (call_id, result);
        }
        assert!(timeout_ms < 60_000, "the code never gets there: {}", result.output);
        timeout_ms *= 2;
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timeout_ends_the_wait_for_a_permission_and_blocks_a_late_approval() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let permission = |call_id: &CallId| {
        let asked = f.events(&sid, "permission.requested").into_iter().find(|e| e["call_id"] == call_id.as_str())?;
        Some(asked["permission_id"].as_str().unwrap().to_owned())
    };

    for write in ["await h.write('late.txt', 'must-not-exist')", "h.write('late.txt', 'must-not-exist')"] {
        let code = format!("{write}; return 'done';");
        let (call_id, result) = run_into_timeout(&runner, &code, |call_id| permission(call_id).is_some()).await;
        let late = f.service.permissions.reply(&f.admin, &permission(&call_id).unwrap(), PermissionDecisionKind::Once);
        assert_eq!(late.unwrap()["status"], "already_resolved", "{write}");
        assert!(result.is_error, "{write}");
        assert!(result.output.contains("TIMEOUT"), "{write}: {}", result.output);
        assert_eq!(result.applied_file_changes, 0, "{write}");
        assert!(!root.join("late.txt").exists(), "{write}");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_nobody_awaits_is_drained_on_approval_and_rejection() {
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
    let perm1 = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(e) =
                f.events(&sid, "permission.requested").into_iter().find(|e| e["call_id"] == "rc-unawaited-approve")
            {
                break e["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    f.service.permissions.reply(&f.admin, &perm1, PermissionDecisionKind::Once).unwrap();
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
    let perm2 = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(e) =
                f.events(&sid, "permission.requested").into_iter().find(|e| e["call_id"] == "rc-unawaited-reject")
            {
                break e["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    f.service.permissions.reply(&f.admin, &perm2, PermissionDecisionKind::Reject).unwrap();
    let res2 = t2.await.unwrap();
    assert!(res2.is_error);
    assert_eq!(res2.applied_file_changes, 0);
    assert!(!root.join("b.txt").exists());
    let v2: Value = serde_json::from_str(&res2.output).unwrap();
    assert_eq!(v2["error"]["code"], "PERMISSION_DENIED");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_keeps_the_batch_report_the_preflight_and_the_error_detail() {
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

    // 3. Preserve the actual preflight verdict on an abnormal runner termination (timeout after
    // isolated microtask throw in the hardened worker-thread sandbox). JSON is checked in process,
    // while plain text has no checker. A valid .mjs file was a poor skipped-check fixture: node --check can pass it.
    for (path, expected, status) in [
        ("kept.json", PreflightCompileStatus::Passed, "passed"),
        ("kept.txt", PreflightCompileStatus::Skipped, "skipped"),
    ] {
        let code = format!(
            "await h.write('{path}', '{{}}'); queueMicrotask(() => {{ throw new Error('crash'); }}); await new Promise(() => {{}});"
        );
        let (_, res_crash) = run_into_timeout(&runner, &code, |_| root.join(path).exists()).await;
        assert!(res_crash.is_error);
        assert_eq!(res_crash.applied_file_changes, 1);
        assert_eq!(res_crash.preflight_status, Some(expected));
        assert_eq!(std::fs::read_to_string(root.join(path)).unwrap().trim(), "{}");
        let v_crash: Value = serde_json::from_str(&res_crash.output).unwrap();
        assert_eq!(v_crash["ok"], false);
        assert!(
            matches!(v_crash["error"]["code"].as_str(), Some("TIMEOUT" | "RUNNER_CRASHED")),
            "unexpected error code: {v_crash}"
        );
        assert_eq!(v_crash["applied_writes_retained"], true);
        assert_eq!(v_crash["applied_changes"].as_array().unwrap().len(), 1);
        assert_eq!(v_crash["preflight"]["status"], status);
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_cannot_call_a_host_tool_that_the_policy_denies() {
    let f = Fixture::new();
    let denying = json!({
        "workspace_id": "isolated", "policy_id": "deny_unapproved", "features_override": { "enable_rationale": false }
    });
    let created = f.service.session_create(&f.admin, command("create-denying", denying)).unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    f.service.ensure_session(&sid).unwrap();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    for (call, script) in [
        ("image", "return h.image_gen({ prompt: 'fox', path: 'fox.png' });"),
        ("deliver", "return h.makefun_deliver({ competition: 'demo', repo: '.' });"),
    ] {
        let result = runner
            .execute(CallId::new(call), "run_code".into(), json!({ "code": script }), CancellationToken::new())
            .await;
        assert!(result.is_error, "{script}: {}", result.output);
        assert!(result.output.contains("PERMISSION_DENIED"), "{script}: {}", result.output);
    }
}
