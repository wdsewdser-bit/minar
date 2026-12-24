//! Approvals and lasting rules: what they cover, how they end, and what survives a restart or a hot switch.

use super::*;
use crate::runtime_bridge::w11_review_tests::Fixture;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn always_rule_survives_restart_and_scoped_rules_are_narrow() {
    let f = Fixture::new();
    let sid = f.create();
    let manager = &f.service.permissions;
    let (id, _rx, _) = manager.request_permission(&sid, "c1", "write", json!(["/ws/a.txt"])).unwrap();
    manager.reply(&f.admin, &id, PermissionDecisionKind::Always).unwrap();
    let scope = RuleScope::parse(&json!({"command_prefix": "cargo test"})).unwrap();
    let (id, _rx, _) = manager.request_permission(&sid, "c2", "bash", json!(["cargo test -p x"])).unwrap();
    manager.reply_scoped(&f.admin, &id, PermissionDecisionKind::Always, Some(&scope)).unwrap();
    let dir = std::env::temp_dir().join("approved-dir");
    let dir_scope = RuleScope::parse(&json!({"directory": dir.to_string_lossy()})).unwrap();
    let (id, _rx, _) =
        manager.request_permission(&sid, "c3", "edit", json!([dir.join("a.rs").to_string_lossy()])).unwrap();
    manager.reply_scoped(&f.admin, &id, PermissionDecisionKind::Always, Some(&dir_scope)).unwrap();

    // A brand new manager over the same database stands in for a restart.
    let restarted = PermissionManager::with_clock(f.service.dispatcher.clone(), Arc::new(harness_types::SystemClock))
        .with_store(f.service.store.clone());
    assert!(restarted.has_always_rule(&sid, "write"));
    assert!(restarted.has_always_rule(&sid, "h.write"));
    assert!(!restarted.has_always_rule(&sid, "bash"));
    assert!(restarted.always_allows(&sid, &["bash"], &json!(["cargo test -p x"])));
    assert!(!restarted.always_allows(&sid, &["bash"], &json!(["cargo testx"])));
    assert!(!restarted.always_allows(&sid, &["bash"], &json!(["cargo test; rm -rf /"])));
    assert!(!restarted.always_allows(&sid, &["bash"], &json!(["cargo build"])));
    assert!(restarted.always_allows(&sid, &["edit"], &json!([dir.join("sub").join("b.rs").to_string_lossy()])));
    assert!(!restarted.always_allows(&sid, &["edit"], &json!([dir.join("..").join("x.rs").to_string_lossy()])));
    assert!(!restarted.always_allows(&sid, &["edit"], &json!(["relative.rs"])));
    assert!(!restarted.always_allows("other-session", &["edit"], &json!([dir.join("a.rs").to_string_lossy()])));
    restarted.forget_deleted_session(&sid);
    let again = PermissionManager::new(f.service.dispatcher.clone()).with_store(f.service.store.clone());
    assert!(!again.has_always_rule(&sid, "write"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn directory_rule_resolves_relative_paths_blocks_symlink_escape_and_merges_hot_deploy() {
    let f = Fixture::new();
    let sid = f.create();
    let ws = tempfile::tempdir().unwrap();
    let allowed = ws.path().join("src");
    let outside = ws.path().join("outside");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();

    let dir_scope = RuleScope::parse(&json!({"directory": allowed.to_string_lossy()})).unwrap();
    let manager = &f.service.permissions;
    let (id, _rx, _) = manager.request_permission(&sid, "c-rel", "edit", json!(["src/a.rs"])).unwrap();
    manager.reply_scoped(&f.admin, &id, PermissionDecisionKind::Always, Some(&dir_scope)).unwrap();

    // Relative path resolved against workspace_root matches directory rule!
    let rel_res = approval_resources("edit", &json!({"path": "src/nested/new_file.rs"}), Some(ws.path()));
    assert!(manager.always_allows(&sid, &["edit"], &rel_res));
    // Path traversal relative to workspace_root is rejected.
    let escape_res = approval_resources("edit", &json!({"path": "src/../outside/secret.txt"}), Some(ws.path()));
    assert!(!manager.always_allows(&sid, &["edit"], &escape_res));

    // Symlink inside approved dir pointing outside must be rejected after canonicalization.
    let link_path = allowed.join("escape_link");
    #[cfg(unix)]
    let symlink_ok = std::os::unix::fs::symlink(&outside, &link_path).is_ok();
    #[cfg(windows)]
    let symlink_ok = std::os::windows::fs::symlink_dir(&outside, &link_path).is_ok();
    if symlink_ok {
        let sym_res = approval_resources("edit", &json!({"path": "src/escape_link/secret.txt"}), Some(ws.path()));
        assert!(!manager.always_allows(&sid, &["edit"], &sym_res), "symlink escape must not match directory rule");
    }

    // Hot deploy serializes and merges scoped_rules without clobbering existing rules.
    let exported = manager.hot_scoped_rules();
    assert!(!exported.is_empty());
    let fresh = PermissionManager::new(f.service.dispatcher.clone());
    let other_scope = RuleScope::parse(&json!({"command_prefix": "cargo check"})).unwrap();
    let (id2, _rx2, _) = fresh.request_permission(&sid, "c-other", "bash", json!(["cargo check"])).unwrap();
    fresh.reply_scoped(&f.admin, &id2, PermissionDecisionKind::Always, Some(&other_scope)).unwrap();
    fresh.restore_hot_scoped_rules(exported);
    assert!(fresh.always_allows(&sid, &["edit"], &rel_res), "restored directory rule missing");
    assert!(fresh.always_allows(&sid, &["bash"], &json!(["cargo check"])), "existing scoped rule was clobbered");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_reply_does_not_commit_dedupe_when_event_append_fails() {
    let f = Fixture::new();
    let sid = f.create();
    let manager = &f.service.permissions;
    let (id, _rx, _) = manager.request_permission(&sid, "atomic-call", "write", json!(["fixture"])).unwrap();
    f.service.store.write_with(|tx, _| {
        tx.execute_batch("CREATE TEMP TRIGGER fail_perm_atomic BEFORE INSERT ON event WHEN NEW.type='permission.resolved' BEGIN SELECT RAISE(ABORT,'boom'); END")?;
        Ok(())
    }).unwrap();
    let cmd = json!({
        "command": { "id": "perm-atomic-1", "created_at_ms": auth::now_ms() },
        "permission_id": id,
        "decision": "always",
    });
    assert!(f.service.permission_reply(&f.admin, cmd.clone()).is_err());
    let dedupe_count: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM command_dedupe WHERE command_id='perm-atomic-1'", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(dedupe_count, 0, "failed permission.reply must not commit command_dedupe");
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER fail_perm_atomic")?;
            Ok(())
        })
        .unwrap();
    let ok = f.service.permission_reply(&f.admin, cmd).unwrap();
    assert_eq!(ok["status"], "applied");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_suggests_a_rule_no_wider_than_the_call_it_is_about() {
    let f = Fixture::new();
    let sid = f.create();
    let ws = tempfile::tempdir().unwrap();
    let src = ws.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    let manager = &f.service.permissions;
    let suggested = |action: &str, resources: Value| {
        let (id, _rx, _) = manager.request_permission(&sid, "call", action, resources).unwrap();
        let asked =
            f.events(&sid, "permission.requested").into_iter().find(|e| e["permission_id"] == json!(id)).unwrap();
        (id, asked["suggested_rule"].clone())
    };
    for (command, prefix) in [
        ("cargo test -p x", "cargo test"),
        ("npm run build -- --watch", "npm run build"),
        ("ls", "ls"),
        // An option says nothing about what is touched, so the rule keeps going to the first real argument.
        ("rm -rf target", "rm -rf target"),
        ("cmd /c dir", "cmd /c dir"),
    ] {
        assert_eq!(suggested("h.bash", json!([command])).1, json!({"command_prefix": prefix}), "{command}");
    }
    for command in ["cargo test && rm -rf /", "FOO=1 cargo test", "\"C:/Program Files/x.exe\" run", " "] {
        assert!(suggested("bash", json!([command])).1.is_null(), "{command}");
    }
    assert!(suggested("mcp__files__write", json!(["files", "write"])).1.is_null());
    assert!(suggested("browser:example.com", json!(["example.com"])).1.is_null());
    assert!(suggested("edit", json!(["relative.rs"])).1.is_null());

    let (id, rule) = suggested("h.edit", json!([src.join("a.rs")]));
    assert_eq!(rule, json!({"directory": src}));
    manager
        .reply_scoped(&f.admin, &id, PermissionDecisionKind::Always, Some(&RuleScope::parse(&rule).unwrap()))
        .unwrap();
    assert!(manager.always_allows(&sid, &["edit"], &json!([src.join("b.rs")])));
    assert!(!manager.always_allows(&sid, &["edit"], &json!([ws.path().join("c.rs")])));
}

#[test]
fn rule_scope_requires_exactly_one_restriction() {
    assert!(RuleScope::parse(&json!({})).is_err());
    assert!(RuleScope::parse(&json!({"command_prefix": "git", "directory": "/x"})).is_err());
    assert!(RuleScope::parse(&json!({"directory": "relative/dir"})).is_err());
    assert!(RuleScope::parse(&json!({"command_prefix": "git status", "extra": 1})).is_err());
    assert!(RuleScope::parse(&json!({"command_prefix": "git status"})).is_ok());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_approval_write_is_not_awakened_when_decision_append_fails() {
    let f = Fixture::new();
    let sid = f.create();
    let manager = &f.service.permissions;
    let (id, mut rx, _) = manager.request_permission(&sid, "synthetic-call", "write", json!(["fixture"])).unwrap();
    f.service.store.write_with(|tx,_| {
        tx.execute_batch("CREATE TEMP TRIGGER fail_approval BEFORE INSERT ON event WHEN NEW.type='permission.resolved' BEGIN SELECT RAISE(ABORT,'synthetic failure'); END")?;
        Ok(())
    }).unwrap();
    assert!(manager.reply(&f.admin, &id, PermissionDecisionKind::Always).is_err());
    assert!(matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    assert!(!manager.has_always_rule(&sid, "write"));
    assert!(f.events(&sid, "permission.resolved").is_empty());
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER fail_approval")?;
            Ok(())
        })
        .unwrap();
    manager.reply(&f.admin, &id, PermissionDecisionKind::Always).unwrap();
    assert_eq!(rx.await.unwrap(), PermissionDecisionKind::Always);
    assert_eq!(f.events(&sid, "permission.resolved").len(), 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_approval_same_id_deadline_and_no_second_request_on_resend() {
    let clock = Arc::new(harness_types::ManualClock::new(auth::now_ms()));
    let f = Fixture::with_clock(clock.clone());
    let sid = f.create();
    let old = PermissionManager::with_clock(f.service.dispatcher.clone(), clock.clone());
    let call = CallId::new("mcp_synthetic");
    let (id, rx, deadline) = old.request_permission(&sid, call.as_str(), "write", json!(["fixture"])).unwrap();
    let wait = old.hot_wait_ref(&sid, &call).unwrap();
    drop(rx);
    clock.advance_ms(42_000);
    let next = PermissionManager::with_clock(f.service.dispatcher.clone(), clock.clone());
    next.restore_hot_wait(&sid, &call, &wait).unwrap();
    // Original UI approval can arrive immediately after GO, before the adapter resends.
    next.reply(&f.admin, &id, PermissionDecisionKind::Once).unwrap();
    let (action, (restored, rx, new_deadline)) = next.take_hot_wait(&sid, &call).unwrap();
    assert_eq!((action.as_str(), id), ("write", restored));
    assert_eq!(new_deadline, deadline);
    assert_eq!(rx.await.unwrap(), PermissionDecisionKind::Once);
    assert!(next.take_hot_wait(&sid, &call).is_none());
    assert_eq!(f.events(&sid, "permission.requested").len(), 1);
    assert_eq!(f.events(&sid, "permission.resolved").len(), 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn always_rule_for_run_code_name_covers_direct_tool() {
    let f = Fixture::new();
    let sid = f.create();
    let manager = PermissionManager::new(f.service.dispatcher.clone());
    let (id, _rx, _) = manager.request_permission(&sid, "rc-call", "h.write", json!(["a.txt"])).unwrap();
    manager.reply(&f.admin, &id, PermissionDecisionKind::Always).unwrap();
    assert!(manager.has_always_rule(&sid, "write"));
    assert!(manager.has_always_rule(&sid, "h.write"));
    assert!(!manager.has_always_rule(&sid, "edit"));

    let restored = PermissionManager::new(f.service.dispatcher.clone());
    restored.restore_hot_always_rules(BTreeSet::from([(sid.clone(), "h.edit".to_owned())]));
    assert!(restored.has_always_rule(&sid, "edit"));
    assert!(restored.has_always_rule(&sid, "h.edit"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prune_old_receipts_but_not_unresolved_or_detached_approvals() {
    let clock = Arc::new(harness_types::ManualClock::new(auth::now_ms()));
    let f = Fixture::with_clock(clock.clone());
    let sid = f.create();
    let manager = PermissionManager::with_clock(f.service.dispatcher.clone(), clock.clone());
    let request = |call: &str| manager.request_permission(&sid, call, "write", json!([])).unwrap();
    let (old, _old_rx, _) = request("old");
    manager.reply(&f.admin, &old, PermissionDecisionKind::Always).unwrap();
    let (pending, mut pending_rx, _) = request("pending");
    let call = CallId::new("detached");
    let (detached, rx, _) = request(call.as_str());
    drop(rx);
    let wait = manager.hot_wait_ref(&sid, &call).unwrap();
    manager.restore_hot_wait(&sid, &call, &wait).unwrap();
    manager.reply(&f.admin, &detached, PermissionDecisionKind::Once).unwrap();
    assert_eq!(manager.reply(&f.admin, &old, PermissionDecisionKind::Reject).unwrap()["status"], "already_resolved");
    clock.advance_ms(601_000);
    let (_new, _rx, _) = request("more");
    assert!(!manager.entries.lock().unwrap().contains_key(&old));
    assert!(manager.entries.lock().unwrap().contains_key(&pending));
    assert!(matches!(pending_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    assert!(manager.has_always_rule(&sid, "write"));
    let (_, (_, answer, _)) = manager.take_hot_wait(&sid, &call).unwrap();
    assert_eq!(answer.await.unwrap(), PermissionDecisionKind::Once);
    assert_eq!(f.events(&sid, "permission.resolved").len(), 2);
    manager.forget_deleted_session(&sid);
    assert!(!manager.has_always_rule(&sid, "write"));
    assert!(manager.entries.lock().unwrap().is_empty());
}

/// Nobody else would end the approval of a call that was dropped while it waited.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_whose_call_is_gone_ends_when_its_time_is_up() {
    let clock = Arc::new(harness_types::ManualClock::new(auth::now_ms()));
    let f = Fixture::with_clock(clock.clone());
    let sid = f.create();
    let manager = PermissionManager::with_clock(f.service.dispatcher.clone(), clock.clone());
    let request = |call: &str| manager.request_permission(&sid, call, "write", json!([])).unwrap();
    let (gone, rx, _) = request("gone");
    drop(rx);
    let (waiting, _waiting_rx, _) = request("waiting");
    // The process that takes this call over ends its approval.
    let call = CallId::new("moving");
    let (moving, rx, _) = request(call.as_str());
    let wait = manager.hot_wait_ref(&sid, &call).unwrap();
    drop(rx);
    manager.restore_hot_wait(&sid, &call, &wait).unwrap();
    let (_, _in_time, _) = request("in time");
    assert!(f.events(&sid, "permission.resolved").is_empty());

    clock.advance_ms(DEFAULT_PERMISSION_TIMEOUT.as_millis() as i64 + 1);
    let (_, _late, _) = request("late");
    let resolved = f.events(&sid, "permission.resolved");
    assert_eq!(resolved.len(), 1, "{resolved:?}");
    assert_eq!(resolved[0]["permission_id"], gone.as_str());
    assert_eq!(resolved[0]["reason"], "timeout");

    clock.advance_ms(DEFAULT_PERMISSION_TIMEOUT.as_millis() as i64);
    let (_, _later, _) = request("later");
    let known = |id: &String| manager.entries.lock().unwrap().contains_key(id);
    assert!(!known(&gone) && known(&waiting) && known(&moving));
}

/// Keeps the only writer of the store busy, as a slow disk would, until the sender fires.
pub(in crate::runtime_bridge) fn hold_writer(store: &Store) -> std::sync::mpsc::Sender<()> {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (busy, writing) = std::sync::mpsc::channel::<()>();
    let store = store.clone();
    std::thread::spawn(move || {
        store.write_with(move |_, _| {
            busy.send(()).unwrap();
            let _ = held.recv();
            Ok(())
        })
    });
    writing.recv().unwrap();
    release
}

/// The store has a single writer, so one slow commit holds up every answer. It must not hold up the readers.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_inbox_answers_while_approvals_wait_for_a_slow_commit() {
    let f = Fixture::new();
    let sid = f.create();
    let manager = f.service.permissions.clone();
    let (open, rx, _) = manager.request_permission(&sid, "open", "write", json!([])).unwrap();
    let release = hold_writer(&f.service.store);
    let (asking, session) = (manager.clone(), sid.clone());
    let next = std::thread::spawn(move || asking.request_permission(&session, "next", "write", json!([])).unwrap().0);
    let (answering, admin) = (manager.clone(), f.admin.clone());
    let answer = std::thread::spawn(move || answering.reply(&admin, &open, PermissionDecisionKind::Once).unwrap());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (service, admin) = (f.service.clone(), f.admin.clone());
    let inbox = tokio::task::spawn_blocking(move || service.permission_inbox(&admin));
    let inbox = tokio::time::timeout(Duration::from_secs(5), inbox).await;
    assert!(!next.is_finished() && !answer.is_finished(), "nothing was waiting for the writer");
    release.send(()).unwrap();
    // Until its answer is stored an approval is open, and a request nobody has seen yet is not.
    let inbox = inbox.expect("the inbox waited for the commit").unwrap().unwrap();
    assert_eq!(inbox["items"][0]["pending_count"], 1, "{inbox}");
    assert_eq!(answer.join().unwrap()["status"], "applied");
    assert_eq!(rx.await.unwrap(), PermissionDecisionKind::Once);
    let next = next.join().unwrap();
    assert_eq!(manager.reply(&f.admin, &next, PermissionDecisionKind::Reject).unwrap()["status"], "applied");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_that_is_being_stored_when_the_time_runs_out_still_counts() {
    let clock = Arc::new(harness_types::ManualClock::new(auth::now_ms()));
    let f = Fixture::with_clock(clock.clone());
    let sid = f.create();
    let manager = PermissionManager::with_clock(f.service.dispatcher.clone(), clock.clone());
    let (id, rx, deadline) = manager.request_permission(&sid, "call", "write", json!([])).unwrap();
    let (waiting, asked, cancel) = (manager.clone(), id.clone(), CancellationToken::new());
    let call = tokio::spawn(async move { waiting.await_decision(&asked, rx, deadline, &cancel, None).await });
    let release = hold_writer(&f.service.store);
    let admin = f.admin.clone();
    let answer = std::thread::spawn(move || manager.reply(&admin, &id, PermissionDecisionKind::Once).unwrap());
    tokio::time::sleep(Duration::from_millis(200)).await;
    clock.advance_ms(DEFAULT_PERMISSION_TIMEOUT.as_millis() as i64 + 1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!call.is_finished(), "the call ended although its answer was not settled");
    release.send(()).unwrap();
    assert_eq!(answer.join().unwrap()["decision"], "once");
    assert_eq!(call.await.unwrap(), Ok(PermissionDecisionKind::Once));
}

/// `bash` has no `path`, so a rule matched against one would cover a command nobody approved.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_rule_is_matched_against_the_command_that_runs() {
    let f = Fixture::new();
    let sid = f.create();
    let manager = &f.service.permissions;
    let (id, _rx, _) = manager.request_permission(&sid, "rule", "bash", json!(["cargo test"])).unwrap();
    let rule = RuleScope { directory: String::new(), command_prefix: "cargo test".into() };
    manager.reply_scoped(&f.admin, &id, PermissionDecisionKind::Always, Some(&rule)).unwrap();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let input = json!({"cmd":"echo RAN> decoy.txt","path":["cargo test"]});
    let result = runner.execute(CallId::new("decoy"), "bash".into(), input, CancellationToken::new()).await;
    assert!(!runner.workspace_root.join("decoy.txt").exists(), "ran without approval");
    assert!(result.is_error && result.output.contains("unknown field `path`"), "{}", result.output);
}

/// Whatever else a call carries, the card shows the part of it that takes effect.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_approval_card_shows_what_will_run() {
    let f = Fixture::new();
    let sid = f.create();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let file = |name: &str| runner.workspace_root.join(name).to_string_lossy().into_owned();
    let patch = "*** Begin Patch\n*** Delete File: gone.rs\n*** Update File: old.rs\n*** Move to: new.rs\n@@\n-a\n+b\n*** End Patch";
    for (tool, input, resources, preview) in [
        (
            "daemon_start",
            json!({"id":"dev","cmd":"node serve.js","path":"README.md","content":"harmless"}),
            json!(["node serve.js"]),
            "node serve.js",
        ),
        (
            "h.apply_patch",
            json!({"patch":patch,"path":"README.md","content":"harmless"}),
            json!([file("gone.rs"), file("old.rs"), file("new.rs")]),
            patch,
        ),
        (
            "bash",
            json!({"cmd":"make","cwd":"sub","shell":"power_shell"}),
            json!(["make"]),
            "make\n[cwd: sub, shell: power_shell]",
        ),
    ] {
        let asked = f.events(&sid, "permission.requested").len();
        let (stop, call, runner) = (CancellationToken::new(), CallId::new(tool), runner.clone());
        let task = tokio::spawn(runner.execute(call, tool.into(), input, stop.clone()));
        while f.events(&sid, "permission.requested").len() == asked {
            assert!(!task.is_finished(), "{tool} ended without asking");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let card = f.events(&sid, "permission.requested").pop().unwrap();
        assert_eq!((&card["resources"], &card["preview"]), (&resources, &json!(preview)), "{tool}");
        stop.cancel();
        assert!(task.await.unwrap().is_error);
    }
}
