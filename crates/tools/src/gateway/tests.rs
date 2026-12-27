use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use harness_store::{Store, StoreConfig};
use harness_types::{HarnessFeatures, RejectionCode};
use serde_json::{json, Value};

use super::shell::BashCall;
use super::write::write_lease;
use super::ToolGateway;
use crate::files::WriteOptions;
use crate::journal::ChangeOperation;
use crate::{CancelToken, ToolsError};

fn test_gateway() -> (tempfile::TempDir, PathBuf, ToolGateway) {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path().join("store"))).unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let gw = ToolGateway::new(&ws, store, HarnessFeatures::default());
    (tmp, ws, gw)
}

#[test]
fn bash_refuses_fields_that_play_no_part_in_the_run() {
    let advertised =
        json!({"cmd":"make","cwd":null,"timeout_ms":5,"rationale":"why","background":false,"foreground_wait_ms":3});
    assert_eq!(BashCall::parse(&advertised).unwrap().cmd, "make");
    for (args, why) in [
        (json!({"cmd":"make","path":["cargo test"]}), "unknown field `path`"),
        (json!({"cmd":"make","command":"cargo test"}), "unknown field `command`"),
        (json!({"cwd":"sub"}), "missing field `cmd`"),
    ] {
        let error = BashCall::parse(&args).unwrap_err().to_string();
        assert!(error.starts_with("invalid argument: bash: ") && error.contains(why), "{error}");
    }
    let twice = serde_json::from_str::<BashCall>(r#"{"cmd":"make","cmd":"cargo test"}"#).unwrap_err();
    assert!(twice.to_string().contains("duplicate field `cmd`"), "{twice}");
}

#[test]
fn a_write_waits_for_the_moment_in_which_another_job_writes() {
    let lock = Mutex::new(());
    let waited_out = || {
        std::thread::scope(|scope| {
            let held = lock.lock().unwrap();
            let other = scope.spawn(|| write_lease(&lock, "cannot write", Value::Null).is_ok());
            std::thread::sleep(Duration::from_millis(20));
            drop(held);
            other.join().unwrap()
        })
    };
    // Under load the pause can outlast the patience, so one overlap of several is enough.
    assert!((0..20).any(|_| waited_out()));
}

#[test]
fn a_failed_write_is_uncertain_only_when_the_file_is_not_as_before() {
    // The store may have lost the row of the change by then; there is one that says uncertain all the same.
    for row_is_lost in [false, true] {
        let (_tmp, ws, mut gw) = test_gateway();
        let (workspace, session) = gw.bootstrap_session().unwrap();
        let store = gw.journal().store().clone();
        let target = ws.join("a.txt");
        std::fs::write(&target, b"old").unwrap();
        // Another program puts a directory in the place of the file at the last moment.
        let rows = store.clone();
        let _hook = crate::files::on_file_step(move |step| {
            if step == "before_atomic_rename" {
                std::fs::remove_file(&target).unwrap();
                std::fs::create_dir(&target).unwrap();
                if row_is_lost {
                    rows.write_with(|tx, _| Ok(tx.execute("DELETE FROM file_change", [])?)).unwrap();
                }
            }
        });
        let result = gw.write("a.txt", "new", WriteOptions { force: true, ..Default::default() });
        let err = result.unwrap_err();
        assert_eq!(err.rejection_code(), Some(RejectionCode::OperationUncertain));
        let change = &gw.journal().entries()[0];
        assert_eq!(change.phase, crate::journal::ChangePhase::Uncertain);
        assert_eq!(err.rejection_detail().unwrap()["change_id"], json!(change.change_id.as_str()));
        let events = store.list_events(session.as_str(), 0, 100).unwrap();
        assert!(events.iter().any(|e| e.event_id.as_str().starts_with("ev-fc-uncertain-")));
        assert_eq!(store.count_file_changes_in_phase(&workspace, "uncertain").unwrap(), 1);
    }
}

#[test]
fn a_gateway_that_joins_a_session_reports_its_jobs_and_daemons_there() {
    let (_tmp, ws, mut first) = test_gateway();
    let (workspace, session) = first.bootstrap_session().unwrap();
    let store = first.journal().store().clone();
    let mut second = ToolGateway::new(&ws, store.clone(), HarnessFeatures::default());
    second.attach_session(workspace, session.clone());
    second.bash("echo", Default::default()).unwrap();
    second.daemon_start("web", "echo", Default::default()).unwrap();
    let events = store.list_events(session.as_str(), 0, 100).unwrap();
    for kind in ["job.changed", "daemon.changed"] {
        assert!(events.iter().any(|event| event.event_type == kind), "{kind}");
    }
}

#[test]
fn delete_locked_enforces_cas_and_rejects_symlinks_and_non_files() {
    let (_tmp, ws, mut gw) = test_gateway();
    let target = ws.join("victim.txt");
    std::fs::write(&target, b"original").unwrap();
    let (orig_full, orig_short) = crate::files::compute_blake3(b"original");

    // Stale revision rejected without deleting.
    let err = gw.delete_locked("victim.txt", "deadbeef").unwrap_err();
    assert_eq!(err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(std::fs::read(&target).unwrap(), b"original");

    // Pre-delete CAS helper rejects external modification under file_write_lock.
    std::fs::write(&target, b"external_edit").unwrap();
    let cas_err = crate::files::atomic_remove_file_cas(&target, &orig_full).unwrap_err();
    assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(std::fs::read(&target).unwrap(), b"external_edit");

    // Non-regular directory is rejected by both delete_locked and atomic_remove_file_cas.
    let dir = ws.join("adir");
    std::fs::create_dir(&dir).unwrap();
    let gone = gw.delete_locked("gone.txt", &orig_short).unwrap_err();
    assert!(matches!(gone, ToolsError::NotFound { .. }), "{gone:?}");
    let dir_err = gw.delete_locked("adir", &orig_short).unwrap_err();
    assert_eq!(dir_err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert!(dir.is_dir());

    // Symlink target is rejected directly by atomic_remove_file_cas when OS allows symlinks.
    let real_file = ws.join("real.txt");
    std::fs::write(&real_file, b"keep-me").unwrap();
    let (real_full, _) = crate::files::compute_blake3(b"keep-me");
    let link = ws.join("link.txt");
    #[cfg(unix)]
    let link_created = std::os::unix::fs::symlink(&real_file, &link).is_ok();
    #[cfg(windows)]
    let link_created = std::os::windows::fs::symlink_file(&real_file, &link).is_ok();
    if link_created {
        let link_err = crate::files::atomic_remove_file_cas(&link, &real_full).unwrap_err();
        assert_eq!(link_err.rejection_code(), Some(RejectionCode::StaleRevision));
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert_eq!(std::fs::read(&real_file).unwrap(), b"keep-me");
    }

    // Valid current revision succeeds.
    let (cur_full, _) = crate::files::compute_blake3(b"external_edit");
    let res = gw.delete_locked("victim.txt", &cur_full).unwrap();
    assert_eq!(res.operation, ChangeOperation::Delete);
    assert!(!target.exists());
}

#[test]
fn a_forced_read_is_never_clipped() {
    let (_tmp, ws, mut gw) = test_gateway();
    let body = format!("HEAD\n{}\nTAIL\n", "a".repeat(40_000));
    std::fs::write(ws.join("big.txt"), body.as_bytes()).unwrap();

    let clipped = gw.call_tool("h.read", json!({ "path": "big.txt" })).unwrap();
    assert_eq!(clipped["output_truncated"], true);
    assert!(clipped["hint"].as_str().unwrap().contains("force: true"), "{}", clipped["hint"]);
    assert!(clipped["content"].as_str().unwrap().len() < body.len());

    let forced = json!({ "path": "big.txt", "force": true });
    let full = gw.call_tool("read", forced.clone()).unwrap();
    assert!(full.get("output_truncated").is_none());
    assert_eq!(full["content"].as_str().unwrap(), body);
    assert!(crate::model_view::classic_read_preview("read", &forced, &full).is_none());
    assert!(crate::model_view::classic_read_preview("read", &json!({ "path": "big.txt" }), &full).is_some());
}

/// Everybody takes the lock of the gateway for a call.
#[test]
fn a_tool_that_panics_leaves_the_gateway_usable() {
    let (_tmp, _ws, gw) = test_gateway();
    let gw = Mutex::new(gw);
    let write = || {
        let arguments = json!({"path": "a.txt", "content": "new", "force": true});
        gw.lock().unwrap().call_tool("h.write", arguments)
    };
    let hook = crate::files::on_file_step(|_| panic!("expected by the test"));
    let error = write().unwrap_err().to_string();
    assert!(error.contains("TOOL_PANICKED") && error.contains("expected by the test"), "{error}");
    drop(hook);
    write().unwrap();
}

#[test]
fn a_call_that_is_cancelled_before_its_turn_does_nothing() {
    let (_tmp, ws, mut gw) = test_gateway();
    let cancel = CancelToken::new();
    let call = gw.independent_call("h.daemon_start", json!({"id": "web", "cmd": "echo"}), Some(cancel.clone()));
    cancel.cancel();
    let result = call();
    assert!(matches!(result, Err(ToolsError::Cancelled(_))) && gw.daemon_list().is_empty(), "{result:?}");
    let written = gw.call_tool_with_cancel("write", json!({"path": "a.txt", "content": "x"}), Some(cancel));
    assert!(matches!(written, Err(ToolsError::Cancelled(_))) && !ws.join("a.txt").exists(), "{written:?}");

    let handed_over = || Err(ToolsError::Cancelled("handed over".to_owned()));
    let wait = ToolGateway::keeper_daemon_ready(&Mutex::new(gw), "web", 1, Duration::from_secs(60), handed_over);
    assert!(matches!(wait, Err(ToolsError::Cancelled(_))), "{wait:?}");
}

#[test]
fn refused_content_is_kept_for_its_path_until_eight_others_push_it_out() {
    let (_tmp, _root, gw) = test_gateway();
    let long = |n: usize| format!("{n:04}{}", "x".repeat(996));
    assert_eq!(gw.keep_refused_write("a", &long(0)[1..]), None, "short enough to send it again");
    let id = gw.keep_refused_write("a", &long(0)).unwrap();
    // The same refusal again takes no second place.
    (0..9).for_each(|_| assert_eq!(gw.keep_refused_write("a", &long(0)), Some(id.clone())));
    let others: Vec<_> = (1..8).map(|n| gw.keep_refused_write("b", &long(n)).unwrap()).collect();
    assert_eq!(gw.kept_write("a", &id), Some(long(0)));
    assert_eq!((gw.kept_write("b", &id), gw.kept_write("a", &others[0])), (None, None));
    gw.keep_refused_write("a", &long(8)).unwrap();
    assert_eq!((gw.kept_write("a", &id), gw.kept_write("b", &others[0])), (None, Some(long(1))));
}
